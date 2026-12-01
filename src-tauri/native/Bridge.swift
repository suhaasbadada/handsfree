import AppKit
import AVFoundation
import ApplicationServices
import QuartzCore
import Carbon
import ServiceManagement
import Speech
import os

// This is the sole production input/owner/deferred-output factory, used by both
// record() and the explicit release probe. Trace is observation, never authority.
final class ProductionAudioTrace {
    private let lock = NSLock()
    weak var capture: AudioCapture?
    weak var engine: AnyObject?
    private(set) var created = false
    private var values: [String: Int] = [:]
    private(set) var frozenUID: String?
    func bind(_ input: AudioCapture) {
        lock.lock(); defer { lock.unlock() }
        capture = input; engine = input.observedEngine; frozenUID = input.frozenUID; created = true
    }
    func count(_ key: String) { lock.lock(); values[key, default: 0] += 1; lock.unlock() }
    func snapshot() -> [String: Int] { lock.lock(); defer { lock.unlock() }; return values }
}

func productionAudioFactory(session: AudioSession, generation: UInt64, epoch: UInt64,
    uid: String?, profile: String, volume: Float, sounds: Bool, outputUID: String?,
    allowed: @escaping () -> Bool, authorized: @escaping () -> Bool,
    sink: @escaping (UInt64, UInt64, UnsafePointer<Float>?, Int32) -> Void,
    trace: ProductionAudioTrace? = nil) -> (@escaping () -> Void) throws -> AudioSession.Operations {
    return { [weak session] routeFailure in
        let capture = try audioStage("input_create") { try AudioCapture(generation: generation, epoch: epoch, microphoneUID: uid,
            sink: { generation, epoch, data, count in
                if count < 0 { routeFailure() } else if allowed() {
                    if count > 0 { session?.acceptedPCM() }
                    sink(generation, epoch, data, count)
                }
            }) }
        trace?.bind(capture)
        capture.routeFailed = { [weak session] in trace?.count("routeFailures"); session?.configurationFailure("input_configuration") }
        capture.validationRequested = { [weak session] in trace?.count("notifications"); session?.inputConfigurationChanged() }
        func certificate(_ final: Bool) throws -> () -> Bool {
            let certify = try final ? capture.prepareDrainCertificate() : capture.prepareValidationCertificate()
            return { let result = certify(); trace?.count(final ? (result ? "finalCertified" : "finalRejected") : (result ? "runtimeCertified" : "runtimeRejected")); return result }
        }
        let input = AudioSession.Operations(prepare: { try capture.prepareSession(allowed: authorized) }, enable: { try capture.enable() },
            close: { capture.closeAcceptance() }, drain: { capture.closeAndDrain() },
            play: { _, _ in }, stopCue: {}, stop: {
                let healthy = capture.stop()
                trace?.count(healthy ? "cleanupPassed" : "cleanupFailed")
                if generation == 0 && capture.certifyRetirement() { trace?.count("wakeRetirementCertified") }
            },
            level: { capture.level() }, outputRate: { 0 }, cancel: { capture.revoke() }, formats: { capture.formatMetadata() },
            validatePrepared: { try capture.validatePrepared() }, prepareDrainCertificate: { try certificate(true) },
            prepareValidationCertificate: { try certificate(false) })
        var endPCM: AVAudioPCMBuffer?
        let makeOutput: (() throws -> SessionAudioOwner.Output)? = sounds ? {
            guard let outputUID, let data = EndCue.data(profile: profile) else { throw NSError(domain: "Completion cue unavailable", code: 1) }
            let pcm = try SessionCuePCM.decode(data); endPCM = pcm
            let output = try SessionCueOutput(format: pcm.format, volume: volume, frozenUID: outputUID)
            trace?.count("outputCreated")
            return output.operations(routeFailure: { [weak session] in session?.configurationFailure("output_configuration") },
                cleanup: { healthy in trace?.count(healthy ? "outputCleanupPassed" : "outputCleanupFailed") })
        } : nil
        return SessionAudioOwner(input: input, makeOutput: makeOutput, cue: { ending in ending ? endPCM : nil }).operations()
    }
}

// Same small controller is exercised by permission-free native tests. Finishing
// waits for actual 16 kHz PCM, cancellation waits for its first actual packet.
struct ReleaseSmokeController {
    enum Action: Equatable { case wait, finish, cancel, timeout }
    let cancelling: Bool
    private(set) var commanded = false
    mutating func next(frames: Int, elapsed: Double) -> Action {
        guard !commanded else { return .wait }
        if elapsed >= 12 { commanded = true; return .timeout }
        if frames >= (cancelling ? 1 : 16000) {
            commanded = true; return cancelling ? .cancel : .finish
        }
        return .wait
    }
    // Effects injected by production and by the permission-free native harness.
    // There is no implicit start/retry and at most one finish/cancel dispatch.
    mutating func drive(frames: Int, elapsed: Double, finish: () -> Void, cancel: () -> Void) -> Action {
        let action = next(frames: frames, elapsed: elapsed)
        switch action {
        case .finish: finish()
        case .cancel, .timeout: cancel()
        case .wait: break
        }
        return action
    }
}

private final class ReleaseSmokeAttempt {
    let lock = NSLock()
    var frames = 0, packets = 0, failures = 0, lateFrames = 0, nonzeroSamples = 0
    var invalidPCM = false, ended = false, retired = false, revoked = false
    let trace = ProductionAudioTrace()
    func allowed() -> Bool { lock.lock(); defer { lock.unlock() }; return !revoked }
    func revoke() { lock.lock(); revoked = true; ended = true; lock.unlock() }
    func pcm(_ data: UnsafePointer<Float>?, _ count: Int32) {
        lock.lock(); defer { lock.unlock() }
        guard count > 0, let data else { failures += 1; return }
        if ended { lateFrames += Int(count) }
        // Inspect transient samples; never persist content or derive speech.
        for index in 0..<Int(count) {
            if !data[index].isFinite { invalidPCM = true }
            else if data[index] != 0 { nonzeroSamples += 1 }
        }
        frames += Int(count); packets += 1
    }
}

private func smokeRunning(_ id: AudioDeviceID) throws -> UInt32 {
    var address = Microphones.property(kAudioDevicePropertyDeviceIsRunningSomewhere)
    var value: UInt32 = 0, size = UInt32(MemoryLayout<UInt32>.size)
    try Microphones.checked(AudioObjectGetPropertyData(id, &address, 0, nil, &size, &value))
    return value
}

// CLI only, before Rust/Tauri setup: no hook, model, paste, statistics, settings
// transaction or permission prompt. All output is bounded metadata, never PCM.
@_cdecl("hf_release_smoke") public func releaseSmoke() -> Int32 {
    var result: [String: Any] = ["schemaVersion": 1, "probe": "production-audio-v1", "passed": false, "attempts": []]
    func emit() { if let bytes = try? JSONSerialization.data(withJSONObject: result, options: [.sortedKeys]), let text = String(data: bytes, encoding: .utf8) { print(text) } }
    // Independent hard watchdog: OS audio calls cannot be forcibly unwound. Exit
    // only this diagnostic process; OS releases its devices. No receipt on hang.
    DispatchQueue.global(qos: .userInitiated).asyncAfter(deadline: .now() + 80) { _exit(70) }
    do {
        guard Thread.isMainThread else { throw NSError(domain: "main_thread_required", code: 1) }
        let app = NSApplication.shared
        app.setActivationPolicy(.prohibited)
        func isolated() -> Bool {
            NSRunningApplication.runningApplications(withBundleIdentifier: "com.handsfree.local")
                .allSatisfy { $0.processIdentifier == ProcessInfo.processInfo.processIdentifier }
        }
        // Conservative: even an idle installed copy may start capturing. Do not
        // cancel it, message it, or mistake its state for this process's proof.
        guard isolated() else { throw NSError(domain: "other_instance_running_quit_explicitly_before_probe", code: 1) }
        guard AVCaptureDevice.authorizationStatus(for: .audio) == .authorized else { throw NSError(domain: "microphone_permission_not_already_granted", code: 1) }
        let settingsURL = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent("Library/Application Support/com.handsfree.local/usage.json")
        let settingsData = try Data(contentsOf: settingsURL)
        guard let settings = try JSONSerialization.jsonObject(with: settingsData) as? [String: Any],
              let sounds = settings["sounds"] as? Bool, let volume = settings["sound_volume"] as? NSNumber,
              let profile = settings["sound_style"] as? String, ["clean", "warm"].contains(profile),
              volume.floatValue.isFinite, (0...100).contains(volume.floatValue) else { throw NSError(domain: "saved_settings_unreadable", code: 1) }
        let uid = settings["microphone_uid"] as? String
        guard settings["microphone_uid"] == nil || settings["microphone_uid"] is NSNull ||
                (uid != nil && !uid!.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty && uid!.utf8.count <= 1024 &&
                 !uid!.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains)) else {
            throw NSError(domain: "saved_microphone_invalid_no_fallback", code: 1)
        }
        let inputID = try Microphones.resolve(uid), outputID = try SessionCueOutput.defaultDevice()
        let selectedUID = try Microphones.string(inputID, kAudioDevicePropertyDeviceUID)
        let defaultUID = try Microphones.defaultUID()
        let outputUID = try Microphones.string(outputID, kAudioDevicePropertyDeviceUID)
        let baseline = try [smokeRunning(inputID), smokeRunning(outputID)]
        guard baseline == [0, 0] else { throw NSError(domain: "device_busy_baseline", code: 1) }
        var transportAddress = Microphones.property(kAudioDevicePropertyTransportType)
        var transport: UInt32 = 0, transportSize = UInt32(MemoryLayout<UInt32>.size)
        try Microphones.checked(AudioObjectGetPropertyData(inputID, &transportAddress, 0, nil, &transportSize, &transport))
        let coverage = transport == kAudioDeviceTransportTypeBuiltIn ? "built-in" : (transport == kAudioDeviceTransportTypeBluetooth || transport == kAudioDeviceTransportTypeBluetoothLE ? "bluetooth" : "other")
        result["inputTransport"] = coverage
        result["permission"] = "authorized"
        result["savedSounds"] = sounds
        result["soundProfile"] = profile
        result["soundVolume"] = volume.floatValue / 100
        result["completionEnabled"] = sounds && volume.floatValue > 0
        result["baselineRunning"] = baseline
        var attempts: [[String: Any]] = []
        for index in 0..<4 {
            let state = ReleaseSmokeAttempt(), start = Date()
            var controller = ReleaseSmokeController(cancelling: index == 3)
            let session = AudioSession(generation: UInt64(index + 1), epoch: 1, sounds: sounds && volume.floatValue > 0,
                authorized: { state.allowed() }, epochAllowed: { state.allowed() }, failure: { state.lock.lock(); state.failures += 1; state.lock.unlock() },
                retired: { _ in state.lock.lock(); state.retired = true; state.lock.unlock() })
            session.start(factory: productionAudioFactory(session: session, generation: UInt64(index + 1), epoch: 1,
                uid: uid, profile: profile, volume: volume.floatValue / 100, sounds: sounds && volume.floatValue > 0,
                outputUID: outputUID, allowed: { state.allowed() }, authorized: { state.allowed() }, sink: { _, _, data, count in state.pcm(data, count) }, trace: state.trace))
            // Not the hardware owner and not AppKit's queue. A blocked owner
            // cannot defeat cancellation or the hard per-attempt deadline.
            DispatchQueue.global(qos: .userInitiated).asyncAfter(deadline: .now() + 12) { [weak session] in
                state.lock.lock(); let retired = state.retired; state.lock.unlock()
                if !retired { state.revoke(); session?.cancel() }
            }
            DispatchQueue.global(qos: .userInitiated).asyncAfter(deadline: .now() + 18) {
                state.lock.lock(); let retired = state.retired; state.lock.unlock()
                if !retired { _exit(71) }
            }
            var timedOut = false, isolationFailed = false
            while true {
                state.lock.lock(); let frames = state.frames, retired = state.retired; state.lock.unlock()
                if retired { break }
                if !isolated() { isolationFailed = true; state.revoke(); session.cancel() }
                let action = controller.drive(frames: frames, elapsed: Date().timeIntervalSince(start), finish: {
                    // finish() synchronously drains accepted packets. Only after
                    // its return is any subsequent PCM forbidden.
                    DispatchQueue.global(qos: .userInitiated).async {
                        session.finish(); state.lock.lock(); state.ended = true; state.lock.unlock()
                    }
                }, cancel: {
                    state.revoke(); session.cancel()
                })
                if action == .timeout { timedOut = true }
                RunLoop.current.run(until: Date().addingTimeInterval(0.02))
            }
            // stop waits for actual retirement; no next attempt may overlap it.
            session.stop()
            RunLoop.current.run(until: Date().addingTimeInterval(0.3))
            let observation = session.snapshot(), trace = state.trace.snapshot()
            let after = try [smokeRunning(inputID), smokeRunning(outputID)]
            let unchanged = try Microphones.resolve(uid) == inputID && Microphones.defaultUID() == defaultUID &&
                Microphones.string(inputID, kAudioDevicePropertyDeviceUID) == selectedUID &&
                SessionCueOutput.defaultDevice() == outputID && Microphones.string(outputID, kAudioDevicePropertyDeviceUID) == outputUID &&
                Data(contentsOf: settingsURL) == settingsData
            state.lock.lock()
            let passed = !timedOut && !isolationFailed && isolated() && controller.commanded && state.failures == 0 &&
                !state.invalidPCM && state.nonzeroSamples > 0 && state.lateFrames == 0 && state.retired && state.trace.created && state.trace.capture == nil && state.trace.engine == nil &&
                state.trace.frozenUID == selectedUID && after == baseline && unchanged && observation.failureStage == nil &&
                trace["cleanupPassed"] == 1 && trace["cleanupFailed"] == nil && trace["outputCleanupFailed"] == nil &&
                (trace["outputCreated"] == nil || trace["outputCleanupPassed"] == 1) && (trace["runtimeRejected"] ?? 0) == 0 &&
                releaseSmokePreparationValid(observation.formats) && state.frames >= (index == 3 ? 1 : 16000) &&
                (index == 3 ? (observation.reason == "cancelled" && trace["outputCreated"] == nil) :
                    (trace["finalCertified"] == 1 && observation.reason == "finished" &&
                     (!(sounds && volume.floatValue > 0) || trace["outputCreated"] == 1)))
            let observationObject = try JSONSerialization.jsonObject(with: JSONEncoder().encode(observation))
            attempts.append(["kind": index == 3 ? "cancel" : "finish", "passed": passed, "frames": state.frames, "packets": state.packets,
                "failures": state.failures, "lateFrames": state.lateFrames, "nonzeroSamples": state.nonzeroSamples, "invalidPCM": state.invalidPCM, "retired": state.retired,
                "captureReleased": state.trace.capture == nil, "engineReleased": state.trace.engine == nil,
                "frozenUIDMatches": state.trace.frozenUID == selectedUID, "unchanged": unchanged, "afterRunning": after,
                "milliseconds": Date().timeIntervalSince(start) * 1000, "trace": trace, "observation": observationObject])
            state.lock.unlock()
            result["attempts"] = attempts
            guard passed else { throw NSError(domain: "attempt_\(index + 1)_failed", code: 1) }
        }
        result["passed"] = true
        emit(); return 0
    } catch {
        // Error domains are bounded stage labels, not file paths/UIDs/content.
        result["error"] = (error as NSError).domain
        emit(); return 1
    }
}

// Main-thread-owned future-admission policy. Updating it never resets a physical
// gesture, revokes an epoch, or touches an accepted recorder/cue.
struct WorkflowPolicy {
    var paused = false
    var excluded = Set<String>()
    func external(bundle: String?, own: Bool) -> Bool {
        guard !paused, !own, let bundle, !bundle.isEmpty else { return false }
        return !excluded.contains(bundle)
    }
    func shortcut(bundle: String?, own: Bool, recording: Bool) -> Bool {
        recording || (!paused && (own || external(bundle: bundle, own: own)))
    }
    func admits(practice: Bool, shortcut: Bool, received: ShortcutTarget?, live: ShortcutTarget, ownPID: pid_t) -> Bool {
        if practice {
            guard live.pid == ownPID else { return false }
            return !shortcut || (!paused && received == live)
        }
        return received == live && live.pid != 0 && external(bundle: live.bundle, own: live.pid == ownPID)
    }
}
private var workflow = WorkflowPolicy()
private var fnReceipt = HoldGesture()
struct ShortcutTarget: Equatable { let pid: pid_t; let bundle: String? }
private var shortcutTargets: [UInt64: ShortcutTarget] = [:]
private var shortcutTicket: UInt64 = 0
private var fnTicket: UInt64 = 0
private func freezeShortcutTarget() {
    shortcutTicket &+= 1
    let app = NSWorkspace.shared.frontmostApplication
    shortcutTargets[shortcutTicket] = ShortcutTarget(pid: app?.processIdentifier ?? 0, bundle: app?.bundleIdentifier)
    // Bounded receipts; eviction fails closed at admission, never substitutes a
    // newer foreground. Tokens are monotonic and never reused on reconfigure.
    if shortcutTargets.count > 512, let oldest = shortcutTargets.keys.min() { shortcutTargets.removeValue(forKey: oldest) }
}
private var currentShortcutTicket: UInt64 = 0

// Main-thread-owned idle listener. The timer does not grant recording authority:
// the Rust FIFO and native original-target admission both recheck the request.
final class WakeAudioGate {
    private let lock = NSLock()
    private var open = true
    private var forwarded = false
    func forward(_ append: () -> Void) {
        guard isOpen else { return }
        append()
        lock.withLock { if open { forwarded = true } }
    }
    func close() { lock.withLock { open = false } }
    var isOpen: Bool { lock.withLock { open } }
    var receivedAudio: Bool { lock.withLock { open && forwarded } }
}
private final class WakeListener {
    let log = Logger(subsystem: "com.handsfree.local", category: "WakeCapture")
    var enabled = false
    var forwarder: WakeAudioGate?
    var timer: Timer?
    var capture: AudioSession?
    var trace: ProductionAudioTrace?
    var task: SFSpeechRecognitionTask?
    var request: SFSpeechAudioBufferRecognitionRequest?
    var recognizer: SFSpeechRecognizer?
    var identity: UUID?
    var owner: ShortcutTarget?
    var deadline: TimeInterval = 0
    var retryAfter: TimeInterval = 0
    var pendingUntil: TimeInterval = 0
    var candidate: UUID?
    var device: AudioDeviceID?
    var reason: Int32 = 0
    var pcmDeadline: TimeInterval = 0
    private var retiring = false
    private var retirementFailed = false
    private var retirementWaiters: [(Bool) -> Void] = []
    var handoffRevision: UInt64 = 0
    // Counters live only for this process and contain no speech or target data.
    var recognitionResults: UInt32 = 0
    var phraseMatches: UInt32 = 0
    var rejectedMatches: UInt32 = 0
    var handedOff: UInt32 = 0

    func stop(completion: ((Bool) -> Void)? = nil) {
        identity = nil; owner = nil; candidate = nil
        forwarder?.close(); forwarder = nil
        if retirementFailed { completion?(false); return }
        if retiring {
            if let completion {
                if retirementWaiters.count < 8 { retirementWaiters.append(completion) }
                else { completion(false) }
            }
            return
        }
        guard let capture, let trace else { completion?(true); return }
        if let completion { retirementWaiters.append(completion) }
        retiring = true
        capture.cancelWhenRetired(on: .main) { [weak self] in
            guard let self, self.capture === capture else { return }
            let facts = trace.snapshot()
            // A revoked preparation can stop cleanly without ever having
            // started, so successful dictation cleanup is not the wake gate.
            if (!trace.created || facts["wakeRetirementCertified"] == 1), trace.engine == nil {
                self.capture = nil; self.trace = nil
            }
            self.request?.endAudio(); self.task?.cancel()
            self.request = nil; self.task = nil; self.recognizer = nil
            self.device = nil
            let waiters = self.retirementWaiters
            self.retirementWaiters.removeAll()
            let stopped = self.capture == nil
            // A failed certificate is sticky. Never replace an uncertified engine.
            self.retiring = false
            self.retirementFailed = !stopped
            for waiter in waiters { waiter(stopped) }
        }
    }

    func tick(_ eligibility: @escaping @convention(c) () -> Int32, _ epoch: @escaping @convention(c) () -> UInt64, _ detected: @escaping @convention(c) (UInt64, UInt64) -> Void) {
        guard enabled else {
            timer?.invalidate(); timer = nil; stop()
            return
        }
        let allowed = eligibility()
        let app = NSWorkspace.shared.frontmostApplication
        let live = ShortcutTarget(pid: app?.processIdentifier ?? 0, bundle: app?.bundleIdentifier)
        let now = ProcessInfo.processInfo.systemUptime
        guard allowed >= 0, recorder == nil, !audioBusy, !IsSecureEventInputEnabled(),
              permissions() & 3 == 3, workflow.external(bundle: live.bundle, own: live.pid == getpid()),
              live.pid > 0, SFSpeechRecognizer.authorizationStatus() == .authorized else { stop(); reason = 0; return }
        if capture != nil && (owner != live || now >= deadline || (try? Microphones.resolve(nil)) != device) { stop() }
        if identity != nil, now >= pcmDeadline, forwarder?.receivedAudio != true {
            stop(); reason = 2; retryAfter = now + 3
        }
        // Contention is not a lifecycle transition. Never start from an unknown
        // snapshot, but don't drop PCM on a concurrent status/settings read.
        guard allowed == 1, capture == nil, now >= retryAfter, now >= pendingUntil else { return }
        guard let recognizer = SFSpeechRecognizer(locale: Locale(identifier: "en-US")),
              recognizer.supportsOnDeviceRecognition else { reason = 1; return }
        let session = UUID()
        let request = SFSpeechAudioBufferRecognitionRequest()
        request.requiresOnDeviceRecognition = true
        request.shouldReportPartialResults = true
        request.contextualStrings = ["HandsFree start"]
        request.taskHint = .confirmation
        guard let device = try? Microphones.resolve(nil),
              let format = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: 16000, channels: 1, interleaved: false)
        else { reason = 2; retryAfter = now + 3; return }
        let gate = WakeAudioGate()
        let failed: () -> Void = { [weak self] in
            DispatchQueue.main.async {
                guard let self, self.identity == session else { return }
                if let observation = self.capture?.snapshot() {
                    self.log.error("Input failed at \(observation.failureStage ?? observation.reason, privacy: .public), code \(observation.failureCode ?? 0, privacy: .public)")
                }
                self.stop(); self.reason = 2; self.retryAfter = ProcessInfo.processInfo.systemUptime + 3
            }
        }
        let trace = ProductionAudioTrace()
        let capture = AudioSession(generation: 0, epoch: 0, sounds: false,
            authorized: { gate.isOpen }, epochAllowed: { gate.isOpen }, failure: failed, retired: { _ in })
        let factory = productionAudioFactory(session: capture, generation: 0, epoch: 0,
            uid: nil, profile: "clean", volume: 0, sounds: false, outputUID: nil,
            allowed: { gate.isOpen }, authorized: { gate.isOpen }, sink: { _, _, samples, count in
            guard count > 0, let samples else { return }
            gate.forward {
                // Conversion owns the incoming pointer only during this callback.
                guard let buffer = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: UInt32(count)),
                      let channel = buffer.floatChannelData?[0] else { return }
                buffer.frameLength = UInt32(count)
                channel.update(from: samples, count: Int(count))
                request.append(buffer)
            }
        }, trace: trace)
        self.capture = capture; self.trace = trace; self.request = request; self.recognizer = recognizer
        self.device = device
        identity = session; owner = live; deadline = now + 25; pcmDeadline = now + 3
        task = recognizer.recognitionTask(with: request) { [weak self] result, error in
            let receivedEpoch = epoch()
            let match = result.map { matchesWakePhrase($0.bestTranscription) } == true
            let terminal = error != nil || result?.isFinal == true
            let hasResult = result != nil
            let errorCode = error.map { ($0 as NSError).code }
            DispatchQueue.main.async {
                guard let self, self.identity == session else { return }
                if hasResult { self.recognitionResults &+= 1 }
                if match { self.phraseMatches &+= 1 }
                guard match, errorCode == nil else {
                    self.candidate = nil
                    if terminal {
                        if let errorCode { self.log.info("Local recognizer ended with code \(errorCode, privacy: .public)") }
                        self.stop(); self.reason = errorCode == nil ? 0 : 3; self.retryAfter = ProcessInfo.processInfo.systemUptime + 1
                    }
                    return
                }
                guard self.candidate == nil else { return }
                guard receivedEpoch == epoch(), eligibility() == 1, !IsSecureEventInputEnabled(),
                      let field = focused(live.pid, stage: "wake"), fieldStatus(field) == .sent,
                      receivedEpoch == epoch(), self.identity == session else { self.rejectedMatches &+= 1; self.reason = 4; return }
                let candidate = UUID()
                self.candidate = candidate
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.45) { [weak self] in
                    guard let self, self.identity == session, self.candidate == candidate else { return }
                    let app = NSWorkspace.shared.frontmostApplication
                    guard receivedEpoch == epoch(), eligibility() == 1, recorder == nil, !audioBusy, !IsSecureEventInputEnabled(),
                          SFSpeechRecognizer.authorizationStatus() == .authorized,
                          (try? Microphones.resolve(nil)) == device,
                          app?.processIdentifier == live.pid, app?.bundleIdentifier == live.bundle,
                          workflow.external(bundle: live.bundle, own: live.pid == getpid()) else { self.rejectedMatches &+= 1; self.stop(); return }
                    self.pendingUntil = ProcessInfo.processInfo.systemUptime + 2
                    let revision = self.handoffRevision
                    self.stop { stopped in
                        guard stopped, self.handoffRevision == revision, self.enabled, recorder == nil, !audioBusy,
                              SFSpeechRecognizer.authorizationStatus() == .authorized,
                              (try? Microphones.resolve(nil)) == device,
                              workflow.external(bundle: live.bundle, own: live.pid == getpid()) else { self.rejectedMatches &+= 1; return }
                        guard let current = focused(live.pid, stage: "wake"), CFEqual(current, field), fieldStatus(current) == .sent,
                              self.handoffRevision == revision, receivedEpoch == epoch(), eligibility() == 1, !IsSecureEventInputEnabled(),
                              NSWorkspace.shared.frontmostApplication?.processIdentifier == live.pid else { self.rejectedMatches &+= 1; return }
                        freezeShortcutTarget()
                        voiceTarget = (shortcutTicket, field)
                        self.handedOff &+= 1
                        detected(shortcutTicket, receivedEpoch)
                    }
                }
            }
        }
        forwarder = gate
        reason = 0
        capture.start(factory: factory)
    }
}
// Apple may transcribe the product name as one word, two words, or hyphenated.
func isWakePhrase(_ text: String) -> Bool {
    let words = text.lowercased().split(whereSeparator: { !$0.isLetter && !$0.isNumber })
    return words == ["handsfree", "start"] || words == ["hands", "free", "start"]
}
private func matchesWakePhrase(_ transcription: SFTranscription) -> Bool {
    if isWakePhrase(transcription.formattedString) { return true }
    // A new phrase after earlier conversation is eligible only if the recognizer
    // reports a real gap. Partial results without usable timing fail closed.
    let segments = transcription.segments
    guard segments.count >= 2 else { return false }
    for count in 1...min(3, segments.count - 1) {
        let index = segments.count - count
        let previous = segments[index - 1]
        guard segments[index].timestamp - (previous.timestamp + previous.duration) >= 0.7 else { continue }
        if isWakePhrase(segments[index...].map(\.substring).joined(separator: " ")) { return true }
    }
    return false
}
private let wakeListener = WakeListener()

@_cdecl("hf_voice_listener") public func voiceListener(_ enabled: Bool, _ eligible: @escaping @convention(c) () -> Int32, _ epoch: @escaping @convention(c) () -> UInt64, _ detected: @escaping @convention(c) (UInt64, UInt64) -> Void) -> Bool {
    main {
        wakeListener.enabled = enabled
        if !enabled {
            wakeListener.handoffRevision &+= 1
            voiceTarget = nil
            wakeListener.timer?.invalidate(); wakeListener.timer = nil
            wakeListener.stop()
            return true
        }
        guard wakeListener.timer == nil else { return true }
        let timer = Timer(timeInterval: 0.35, repeats: true) { _ in wakeListener.tick(eligible, epoch, detected) }
        wakeListener.timer = timer
        RunLoop.main.add(timer, forMode: .common)
        return true
    }
}

@_cdecl("hf_voice_permission") public func voicePermission(_ prompt: Bool) -> Int32 {
    main {
        guard SFSpeechRecognizer(locale: Locale(identifier: "en-US"))?.supportsOnDeviceRecognition == true else { return 4 }
        switch SFSpeechRecognizer.authorizationStatus() {
        case .authorized: return 1
        case .notDetermined:
            if prompt { SFSpeechRecognizer.requestAuthorization { _ in } }
            return 2
        default: return 3
        }
    }
}

@_cdecl("hf_voice_armed") public func voiceArmed() -> Bool { main { wakeListener.identity != nil && wakeListener.forwarder?.receivedAudio == true } }
@_cdecl("hf_voice_reason") public func voiceReason() -> Int32 { main { wakeListener.reason } }
@_cdecl("hf_voice_diagnostic") public func voiceDiagnostic(_ buffer: UnsafeMutablePointer<UInt8>?, _ capacity: Int32) -> Int32 {
    main {
        jsonOutput(["recognizer_results": wakeListener.recognitionResults, "phrase_matches": wakeListener.phraseMatches,
                    "rejected_matches": wakeListener.rejectedMatches, "handoff_requests": wakeListener.handedOff], buffer, capacity)
    }
}
@_cdecl("hf_voice_retiring") public func voiceRetiring() -> Bool { main { wakeListener.capture != nil && wakeListener.identity == nil } }
private func retireWakeForRecording(clearReceipt: Bool) -> Bool {
    let ready = DispatchSemaphore(value: 0)
    let outcome = WakeRetirementResult()
    main {
        wakeListener.handoffRevision &+= 1
        if clearReceipt { voiceTarget = nil }
        wakeListener.stop { stopped in outcome.set(stopped); ready.signal() }
    }
    // The Rust control FIFO can wait briefly; AppKit must never wait for itself.
    if !Thread.isMainThread { _ = ready.wait(timeout: .now() + 2) }
    return outcome.stopped
}
private final class WakeRetirementResult {
    private let lock = NSLock()
    private var result = false
    func set(_ stopped: Bool) { lock.withLock { result = stopped } }
    var stopped: Bool { lock.withLock { result } }
}
@_cdecl("hf_voice_suspend") public func voiceSuspend() -> Bool { retireWakeForRecording(clearReceipt: true) }

private var voiceTarget: (ticket: UInt64, field: AXUIElement)?
private var voiceDeliveryGeneration: UInt64?
@_cdecl("hf_shortcut_ticket") public func receiptTicket() -> UInt64 { main { currentShortcutTicket } }
private func shortcutAllowed() -> Bool {
    let app = NSWorkspace.shared.frontmostApplication
    return workflow.shortcut(bundle: app?.bundleIdentifier,
        own: app?.processIdentifier == ProcessInfo.processInfo.processIdentifier,
        recording: recorder != nil)
}
struct LoginSnapshot: Encodable {
    let status: String
    let error: String?
}
// Injectable effects keep policy tests independent of actual login registration.
func loginChange(_ enabled: Bool, status: () -> String,
                 register: () throws -> Void, unregister: () throws -> Void) -> LoginSnapshot {
    do {
        let current = status()
        if enabled && current != "enabled" && current != "approval_required" { try register() }
        if !enabled && current != "not_registered" && current != "not_found" { try unregister() }
        return LoginSnapshot(status: status(), error: nil)
    } catch { return LoginSnapshot(status: status(), error: error.localizedDescription) }
}
private func loginStatus() -> String {
    switch SMAppService.mainApp.status {
    case .enabled: return "enabled"
    case .requiresApproval: return "approval_required"
    case .notRegistered: return "not_registered"
    case .notFound: return "not_found"
    @unknown default: return "unknown"
    }
}
private func jsonOutput<T: Encodable>(_ value: T, _ buffer: UnsafeMutablePointer<UInt8>?, _ capacity: Int32) -> Int32 {
    guard let buffer, capacity > 0, let data = try? JSONEncoder().encode(value), data.count <= Int(capacity) else { return -1 }
    data.copyBytes(to: buffer, count: data.count)
    return Int32(data.count)
}
@_cdecl("hf_workflow_status") public func workflowStatus(_ buffer: UnsafeMutablePointer<UInt8>?, _ capacity: Int32) -> Int32 {
    main {
        struct Snapshot: Encodable { let paused: Bool; let excluded_bundle_ids: [String]; let login: LoginSnapshot }
        return jsonOutput(Snapshot(paused: workflow.paused, excluded_bundle_ids: workflow.excluded.sorted(), login: LoginSnapshot(status: loginStatus(), error: nil)), buffer, capacity)
    }
}
@_cdecl("hf_paused") public func configurePaused(_ paused: Bool) { main {
    workflow.paused = paused
    if paused { wakeListener.handoffRevision &+= 1; voiceTarget = nil; wakeListener.stop() }
} }
@_cdecl("hf_is_paused") public func isPaused() -> Bool { main { workflow.paused } }
@_cdecl("hf_excluded") public func configureExcluded(_ json: UnsafePointer<CChar>) {
    let ids = (try? JSONDecoder().decode([String].self, from: Data(String(cString: json).utf8))) ?? []
    main { workflow.excluded = Set(ids) }
}
@_cdecl("hf_running_apps") public func runningApps(_ buffer: UnsafeMutablePointer<UInt8>?, _ capacity: Int32) -> Int32 {
    main {
        struct App: Encodable { let bundle_id: String; let name: String }
        var seen = Set<String>()
        let apps = NSWorkspace.shared.runningApplications.compactMap { app -> App? in
            guard app.activationPolicy == .regular, app.processIdentifier != ProcessInfo.processInfo.processIdentifier,
                  let id = app.bundleIdentifier, !id.isEmpty, seen.insert(id).inserted else { return nil }
            return App(bundle_id: id, name: app.localizedName ?? id)
        }.sorted { $0.bundle_id < $1.bundle_id }
        return jsonOutput(apps, buffer, capacity)
    }
}
@_cdecl("hf_login") public func configureLogin(_ enabled: Bool, _ buffer: UnsafeMutablePointer<UInt8>?, _ capacity: Int32) -> Int32 {
    main {
        jsonOutput(loginChange(enabled, status: loginStatus,
            register: { try SMAppService.mainApp.register() },
            unregister: { try SMAppService.mainApp.unregister() }), buffer, capacity)
    }
}
@_cdecl("hf_login_settings") public func openLoginSettings() { main { SMAppService.openSystemSettingsLoginItems() } }

// All AppKit / recorder / AX state is confined to the main thread.
private func main<T>(_ body: () -> T) -> T {
    if Thread.isMainThread { return body() }
    return DispatchQueue.main.sync(execute: body)
}
// Nil truly removes the app override: future OS changes remain live in System.
// Injectable assignment tests exercise the same guarded adapter without capture.
func applyAppearance(_ mode: Int32, assign: (NSAppearance?) -> Void) -> Bool {
    guard (0...2).contains(mode) else { return false }
    let appearance = mode == 0 ? nil : NSAppearance(named: mode == 1 ? .aqua : .darkAqua)
    guard mode == 0 || appearance != nil else { return false }
    assign(appearance)
    return true
}
@_cdecl("hf_appearance") public func setAppearance(_ mode: Int32) -> Bool {
    main { applyAppearance(mode) { NSApplication.shared.appearance = $0 } }
}
// Only the dashboard lifecycle changes Dock presence. Recording never calls this.
@_cdecl("hf_dashboard_visible") public func dashboardVisible(_ visible: Bool) -> Bool {
    main {
        let app = NSApplication.shared
        if visible, let name = Bundle.main.object(forInfoDictionaryKey: "CFBundleIconFile") as? String {
            let path = Bundle.main.bundleURL.appendingPathComponent("Contents/Resources").appendingPathComponent(name.hasSuffix(".icns") ? name : name + ".icns")
            if let icon = NSImage(contentsOf: path) { app.applicationIconImage = icon }
        }
        // No activate()/makeKey(): only an explicit dashboard open may focus UI.
        return app.setActivationPolicy(visible ? .regular : .accessory)
    }
}
@_cdecl("hf_activation_policy") public func activationPolicy() -> Int32 {
    main { Int32(NSApplication.shared.activationPolicy().rawValue) }
}
private typealias Callback = @convention(c) (Int32) -> Void
private var callback: Callback?
private var tap: CFMachPort?
private var source: CFRunLoopSource?
private var hookReason: Int32 = 0 // 0 unattempted, 1 connected, 2 permission, 3 port, 4 source, 5 disabled
private var recorder: AudioSession?
private var lastAudioGeneration: UInt64 = 0
private var lastAudioEpoch: UInt64 = 0
private var lastAudioObservation: AudioSession.Observation?
private var recordingElapsed: (() -> Double)?
private var recordingLimit: UInt32 = 120

@_cdecl("hf_microphones") public func microphones(_ buffer: UnsafeMutablePointer<UInt8>?, _ capacity: Int32) -> Int32 {
    main {
        guard let buffer, capacity > 0 else { return -1 }
        do {
            struct Snapshot: Encodable { let devices: [MicrophoneDevice]; let default_uid: String? }
            let data = try JSONEncoder().encode(Snapshot(devices: Microphones.devices(), default_uid: Microphones.defaultUID()))
            guard data.count <= Int(capacity) else { return -1 }
            data.copyBytes(to: buffer, count: data.count)
            return Int32(data.count)
        } catch { return -1 }
    }
}
private var meter: Timer?
private var panel: NSPanel?
private var pill: PillView?
private var targetPID: pid_t = 0
private var target: AXUIElement?
private var targetFailure: PasteResult = .originalFocusUnavailable
private var compatibilityEnabled = false
private var deliverySession: DeliverySession?
private var targetWindow: AXUIElement?
@_cdecl("hf_compatibility") public func configureCompatibility(_ enabled: Bool) -> Bool {
    main { compatibilityEnabled = enabled; return true }
}
private var focusObserver: AXObserver?
private var overlayGeneration = 0
private var clipboardGeneration = 0
private var restoreClipboard: (() -> Void)?
private var soundsEnabled = false
private var endCue: AVAudioPlayer?
private var cueVolume: Float = 0.5
private var audioBusy = false
private var shortcutCode: Int64 = 63
private var shortcutModifiers: UInt32 = 0
private var captureUntil = Date.distantPast
private var shortcutDown = false
// Physical lifetime remains latched after cancellation, limit or HUD Finish.
struct HoldGesture {
    var held = false
    private var active = false
    private var cancelled = false
    private(set) var token: UInt64 = 0
    mutating func key(down: Bool, valid: Bool) -> Int32? {
        if down {
            guard !held else { return nil }
            held = true
            guard valid else { return nil }
            token &+= 1; active = true; cancelled = false; return 1
        }
        held = false
        return finish()
    }
    mutating func finish() -> Int32? {
        guard active else { return nil }
        active = false; return 2
    }
    mutating func interrupt() -> Int32? {
        guard active && !cancelled else { return nil }
        cancelled = true; return 3
    }
}
private var holdGesture = HoldGesture()
struct HoldFocusWatch {
    private(set) var tokens = Set<UInt64>()
    mutating func press(_ token: UInt64) { tokens.insert(token) }
    mutating func complete(_ token: UInt64) { tokens.remove(token) }
}
private var holdFocusWatch = HoldFocusWatch()
private func interruptHoldFocus() {
    for token in holdFocusWatch.tokens { gestureCallback?(3, 1, token) }
}
@_cdecl("hf_gesture_complete") public func gestureComplete(_ token: UInt64) {
    main { holdFocusWatch.complete(token) }
}
private var pushToTalk = false
private var startGate: (@convention(c) (UInt64) -> Bool)?
@_cdecl("hf_start_gate") public func configureStartGate(_ cb: @escaping @convention(c) (UInt64) -> Bool) { main { startGate = cb } }
private var gestureCallback: (@convention(c) (Int32, Int32, UInt64) -> Void)?
private var activationObserver: NSObjectProtocol?
private func emitHold(_ edge: Int32?) {
    if edge == 1 {
        freezeShortcutTarget(); currentShortcutTicket = shortcutTicket
        holdFocusWatch.press(holdGesture.token)
    }
    if let edge { gestureCallback?(edge, 1, holdGesture.token) }
}
private func resetHold() {
    fnReceipt = HoldGesture()
    fnReceipt.held = CGEventSource.keyState(.combinedSessionState, key: 63)
    interruptHoldFocus()
    emitHold(holdGesture.interrupt())
    emitHold(holdGesture.finish())
    holdGesture.held = CGEventSource.keyState(.combinedSessionState, key: CGKeyCode(shortcutCode))
}
@_cdecl("hf_gesture_hook") public func gestureHook(_ cb: @escaping @convention(c) (Int32, Int32, UInt64) -> Void) { main { gestureCallback = cb } }
@_cdecl("hf_mode") public func recordingMode(_ mode: Int32) -> Bool {
    main { resetHold(); pushToTalk = mode == 1; callback?(6); return true }
}
// Snapshots come only from NSApp.windows, never the system window list. Tauri's
// tray-icon owns an NSStatusItem whose button.window is the status-bar frame;
// its mouseDown opens an NSMenu before any menu action is dispatched.
struct HoldControlWindow {
    let frame: NSRect
    let level: NSWindow.Level
    let visible: Bool
}
enum HoldControls {
    static func contains(_ type: CGEventType, quartzPoint: CGPoint, screenTop: CGFloat,
                         capsule: NSRect?, windows: [HoldControlWindow]) -> Bool {
        guard type == .leftMouseDown || type == .rightMouseDown || type == .otherMouseDown else { return false }
        // CGEvent uses the primary screen's top-left; AppKit uses its bottom-left.
        // Do not sample the later cursor position while routing a queued event.
        let point = NSPoint(x: quartzPoint.x, y: screenTop - quartzPoint.y)
        if type == .leftMouseDown, capsule?.contains(point) == true { return true }
        return windows.contains {
            $0.visible && ($0.level == .statusBar || $0.level == .popUpMenu) && $0.frame.contains(point)
        }
    }
}
// The production physical-event router is injectable without a tap, windows,
// microphone or permissions. Control hit-testing affects mouse-down only; it
// does not retire HoldFocusWatch or bypass AX/activation/security surveillance.
func routeHoldEvent(_ type: CGEventType, _ event: CGEvent, gesture: inout HoldGesture,
                    shortcutCode: Int64, shortcutModifiers: UInt32,
                    otherHeld: () -> Bool, allowed: () -> Bool,
                    ownControl: () -> Bool) -> Int32? {
    let code = event.getIntegerValueField(.keyboardEventKeycode)
    var mods: UInt32 = 0
    for (flag, bit): (CGEventFlags, UInt32) in [(.maskControl, 1), (.maskAlternate, 2), (.maskShift, 4), (.maskCommand, 8)] {
        if event.flags.contains(flag) { mods |= bit }
    }
    let fn = shortcutCode == 63
    let primaryEvent = code == shortcutCode && (fn ? type == .flagsChanged : type == .keyDown || type == .keyUp)
    if primaryEvent {
        let down = fn ? event.flags.contains(.maskSecondaryFn) : type == .keyDown
        let valid = mods == (fn ? 0 : shortcutModifiers) && !otherHeld() && (fn || !event.flags.contains(.maskSecondaryFn)) && event.getIntegerValueField(.keyboardEventAutorepeat) == 0
        return gesture.key(down: down, valid: valid && allowed())
    } else if type == .flagsChanged && !fn && (mods & shortcutModifiers) != shortcutModifiers {
        // Release of the first required modifier finishes, but primary stays latched.
        return gesture.finish()
    } else if type == .keyDown || type == .flagsChanged || type == .leftMouseDown || type == .rightMouseDown || type == .otherMouseDown || type == .scrollWheel {
        let mouseDown = type == .leftMouseDown || type == .rightMouseDown || type == .otherMouseDown
        if !(mouseDown && ownControl()) { return gesture.interrupt() }
    }
    return nil
}
private func holdEvent(_ type: CGEventType, _ event: CGEvent) {
    let edge = routeHoldEvent(type, event, gesture: &holdGesture,
        shortcutCode: shortcutCode, shortcutModifiers: shortcutModifiers,
        otherHeld: {
            (0..<128).contains { key in
                key != Int(shortcutCode) && ![54,55,56,57,58,59,60,61,62,63].contains(key) && CGEventSource.keyState(.combinedSessionState, key: CGKeyCode(key))
            }
        }, allowed: shortcutAllowed, ownControl: {
            guard let screenTop = NSScreen.screens.first?.frame.maxY else { return false }
            return HoldControls.contains(type, quartzPoint: event.location,
                screenTop: screenTop,
                capsule: panel?.isVisible == true ? panel?.frame : nil,
                windows: NSApp.windows.map { HoldControlWindow(frame: $0.frame, level: $0.level, visible: $0.isVisible) })
        })
    emitHold(edge)
    let code = event.getIntegerValueField(.keyboardEventKeycode)
    if type == .keyDown && code == 53 { callback?(4) }
}
enum ShortcutPolicy {
    static func matches(code: Int64, modifiers: UInt32, expectedCode: Int64, expectedModifiers: UInt32, repeatEvent: Bool, alreadyDown: Bool) -> Bool {
        code == expectedCode && modifiers == expectedModifiers && !repeatEvent && !alreadyDown
    }
}
@_cdecl("hf_shortcut") public func configureShortcut(_ code: Int32, _ modifiers: UInt32) {
    main { resetHold(); shortcutCode = Int64(code); shortcutModifiers = modifiers; resetHold(); shortcutDown = false; callback?(6) }
}
@_cdecl("hf_capture_shortcut") public func captureShortcut(_ active: Bool) {
    main { resetHold(); captureUntil = active ? Date().addingTimeInterval(30) : .distantPast; shortcutDown = false; callback?(6) }
}

// Shared geometry is exercised without displaying UI or capturing microphone audio.
enum CapsuleGeometry {
    static let size = NSSize(width: 150, height: 44)
    static let processingSize = NSSize(width: 54, height: 28)
    static func rect(phase: Int) -> NSRect {
        let s = phase == 2 ? processingSize : size
        // Keep the visible bottom edge and horizontal center fixed while shrinking.
        return NSRect(x: (size.width - s.width) / 2, y: 0, width: s.width, height: s.height)
    }
    static func transition(from: NSRect, to: NSRect, progress: CGFloat) -> NSRect {
        let t = min(1, max(0, progress))
        let eased = t * t * (3 - 2 * t)
        return NSRect(x: from.minX + (to.minX - from.minX) * eased,
                      y: from.minY + (to.minY - from.minY) * eased,
                      width: from.width + (to.width - from.width) * eased,
                      height: from.height + (to.height - from.height) * eased)
    }
    static let hitSize: CGFloat = 34
    // Screen coordinates: NSButton draws flipped (positive y points down).
    static func checkmark(in bounds: NSRect) -> [NSPoint] {
        let c = NSPoint(x: bounds.midX, y: bounds.midY)
        return [NSPoint(x: c.x - 5, y: c.y), NSPoint(x: c.x - 1.5, y: c.y + 3.5), NSPoint(x: c.x + 5.5, y: c.y - 4)]
    }
}
enum StartCue {
    static let rate = 48000
    static let duration = 0.120
    static func data(profile: String = "clean", resourceRoot: URL? = Bundle.main.resourceURL) -> Data? {
        guard ["clean", "warm"].contains(profile), let url = resourceRoot?.appendingPathComponent("sounds/\(profile)-start.wav") else { return nil }
        return try? Data(contentsOf: url)
    }
}
enum EndCue {
    static let duration = 0.240
    static func data(profile: String = "clean", resourceRoot: URL? = Bundle.main.resourceURL) -> Data? {
        guard ["clean", "warm"].contains(profile), let url = resourceRoot?.appendingPathComponent("sounds/\(profile)-end.wav") else { return nil }
        return try? Data(contentsOf: url)
    }
}
private var cueProfile = "clean"
@_cdecl("hf_sound_style") public func soundStyle(_ style: Int32) {
    // Only selects the next session. Never mutates an active player's profile.
    main { cueProfile = style == 1 ? "warm" : "clean" }
}
@_cdecl("hf_sound_volume") public func soundVolume(_ volume: Float) {
    main { cueVolume = volume.isFinite ? min(1, max(0, volume)) : 0.5; endCue?.volume = cueVolume }
}
enum CuePolicy {
    static func canPreview(idle: Bool, busy: Bool, recording: Bool, playing: Bool) -> Bool {
        idle && !busy && !recording && !playing
    }
    static func canCapture(current: Bool, allowed: Bool) -> Bool { current && allowed }
}
@_cdecl("hf_preview_sound") public func previewSound() -> Bool {
    main {
        guard CuePolicy.canPreview(idle: true, busy: audioBusy, recording: recorder != nil, playing: endCue?.isPlaying == true) else { return false }
        guard let data = EndCue.data(profile: cueProfile), let player = try? AVAudioPlayer(data: data) else { return false }
        endCue = player; player.volume = cueVolume
        return player.play()
    }
}
@_cdecl("hf_sounds") public func sounds(_ enabled: Bool) {
    main {
        soundsEnabled = enabled
        if !enabled { endCue?.stop() }
    }
}

private class OverlayPanel: NSPanel {
    override var canBecomeKey: Bool { false }
    override var canBecomeMain: Bool { false }
}
// Resolve against the view, not a launch-time preference: an already-visible
// nonactivating capsule follows system appearance without changing its owner.
struct CapsulePalette {
    let surface: NSColor
    let text: NSColor
    let accent: NSColor
    let button: NSColor
    let primary: NSColor
    let primaryText: NSColor
    let border: NSColor
    init(appearance: NSAppearance) {
        let dark = appearance.bestMatch(from: [.aqua, .darkAqua]) == .darkAqua
        func rgb(_ hex: UInt32) -> NSColor {
            NSColor(srgbRed: CGFloat((hex >> 16) & 255) / 255,
                green: CGFloat((hex >> 8) & 255) / 255, blue: CGFloat(hex & 255) / 255, alpha: 1)
        }
        surface = rgb(dark ? 0x292725 : 0xfffefa)
        text = rgb(dark ? 0xf3efea : 0x302e2d)
        accent = rgb(dark ? 0xe69b91 : 0xa64a45)
        button = rgb(dark ? 0x3b3733 : 0xf0eeeb)
        primary = accent
        primaryText = rgb(dark ? 0x292522 : 0xfffefa)
        border = rgb(dark ? 0x827970 : 0x706b68)
    }
}
private class CapsuleButton: NSButton {
    override var isFlipped: Bool { true }
    var hovered = false
    var finish = false
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }
    override func updateTrackingAreas() {
        for area in trackingAreas { removeTrackingArea(area) }
        addTrackingArea(NSTrackingArea(rect: bounds, options: [.mouseEnteredAndExited, .activeAlways, .inVisibleRect], owner: self))
        super.updateTrackingAreas()
    }
    override func mouseEntered(with event: NSEvent) { hovered = true; needsDisplay = true }
    override func mouseExited(with event: NSEvent) { hovered = false; needsDisplay = true }
    override func draw(_ dirtyRect: NSRect) {
        let palette = CapsulePalette(appearance: effectiveAppearance)
        let fill = finish ? palette.primary : palette.button
        (hovered ? fill.blended(withFraction: 0.12, of: finish ? palette.primaryText : palette.text) ?? fill : fill).setFill()
        NSBezierPath(ovalIn: bounds.insetBy(dx: 3, dy: 3)).fill()
        (finish ? palette.primaryText : palette.text).setStroke()
        let path = NSBezierPath(); path.lineWidth = 1.8; path.lineCapStyle = .round; path.lineJoinStyle = .round
        if finish {
            let points = CapsuleGeometry.checkmark(in: bounds)
            path.move(to: points[0]); path.line(to: points[1]); path.line(to: points[2])
        } else {
            let x = bounds.midX, y = bounds.midY
            path.move(to: NSPoint(x: x - 3.5, y: y - 3.5)); path.line(to: NSPoint(x: x + 3.5, y: y + 3.5))
            path.move(to: NSPoint(x: x - 3.5, y: y + 3.5)); path.line(to: NSPoint(x: x + 3.5, y: y - 3.5))
        }
        path.stroke()
    }
}

class PillView: NSView {
    var onAction: (Int32) -> Void = { callback?($0) }
    var phase = 0
    var level: CGFloat = 0
    var tick: CGFloat = 0
    var elapsed: Double = 0
    var limit: UInt32 = 120
    var audioReady = false {
        didSet {
            if phase == 1 { setAccessibilityLabel(audioReady ? "HandsFree listening" : "HandsFree starting") }
        }
    }
    var showsStartupIndicator: Bool { phase == 1 && !audioReady }
    var startupIndicatorCenter: NSPoint { NSPoint(x: capsuleRect.midX, y: capsuleRect.midY) }
    var showsCaptureMeter: Bool { phase == 1 && audioReady }
    var captureTimerText: String? { showsCaptureMeter ? Self.timerText(elapsed: elapsed, limit: limit) : nil }
    static func timerText(elapsed: Double, limit: UInt32) -> String {
        let seconds = elapsed.isFinite ? Int(min(Double(limit), max(0, elapsed))) : 0
        return String(format: "%d:%02d / %d:%02d", seconds / 60, seconds % 60, limit / 60, limit % 60)
    }
    private var shrinkFrom = CapsuleGeometry.rect(phase: 1)
    private var shrinkStarted: CFTimeInterval?
    var capsuleRect: NSRect {
        let target = CapsuleGeometry.rect(phase: phase)
        guard let start = shrinkStarted, !NSWorkspace.shared.accessibilityDisplayShouldReduceMotion else { return target }
        return CapsuleGeometry.transition(from: shrinkFrom, to: target, progress: CGFloat((CACurrentMediaTime() - start) / 0.22))
    }
    private let cancelButton = CapsuleButton(frame: NSRect(x: 5, y: 5, width: CapsuleGeometry.hitSize, height: CapsuleGeometry.hitSize))
    private let finishButton = CapsuleButton(frame: NSRect(x: 111, y: 5, width: CapsuleGeometry.hitSize, height: CapsuleGeometry.hitSize))
    override init(frame: NSRect) {
        super.init(frame: frame)
        setAccessibilityElement(true); setAccessibilityRole(.group)
        cancelButton.title = ""; cancelButton.isBordered = false
        cancelButton.target = self; cancelButton.action = #selector(cancelRecording)
        cancelButton.setAccessibilityLabel("Cancel dictation"); cancelButton.toolTip = "Cancel · Escape"; cancelButton.setAccessibilityIdentifier("handsfree-cancel")
        finishButton.title = ""; finishButton.isBordered = false; finishButton.finish = true
        finishButton.target = self; finishButton.action = #selector(finishRecording)
        finishButton.setAccessibilityLabel("Finish dictation"); finishButton.toolTip = "Finish dictation"; finishButton.setAccessibilityIdentifier("handsfree-finish")
        addSubview(cancelButton); addSubview(finishButton)
    }
    required init?(coder: NSCoder) { fatalError("init(coder:) has not been implemented") }
    override func viewDidChangeEffectiveAppearance() {
        super.viewDidChangeEffectiveAppearance()
        needsDisplay = true
        subviews.forEach { $0.needsDisplay = true }
    }
    @objc private func cancelRecording() { onAction(4) }
    @objc private func finishRecording() { onAction(5) }
    func setPhase(_ value: Int) {
        let previous = phase
        shrinkFrom = capsuleRect
        phase = value
        shrinkStarted = previous == 1 && value == 2 ? CACurrentMediaTime() : nil
        tick = 0
        cancelButton.isHidden = value != 1
        finishButton.isHidden = value != 1
        setAccessibilityValue(nil)
        setAccessibilityLabel(value == 1 ? (audioReady ? "HandsFree listening" : "HandsFree starting") : value == 2 ? "Transcribing" : value == 4 ? "No speech" : value == 5 ? "Copied" : "HandsFree needs attention. Open settings")
        setAccessibilityHelp(value == 1 ? (pushToTalk ? "Release the shortcut to finish. Escape cancels." : "Press the shortcut again or use Finish dictation to finish. Escape cancels.") : value == 2 ? "Press Escape or use Cancel in HandsFree to cancel dictation." : nil)
    }
    override func draw(_ dirtyRect: NSRect) {
        let capsule = capsuleRect
        let palette = CapsulePalette(appearance: effectiveAppearance)
        palette.surface.setFill()
        NSBezierPath(roundedRect: capsule.insetBy(dx: 1, dy: 1), xRadius: capsule.height / 2, yRadius: capsule.height / 2).fill()
        palette.border.setStroke()
        NSBezierPath(roundedRect: capsule.insetBy(dx: 1, dy: 1), xRadius: capsule.height / 2, yRadius: capsule.height / 2).stroke()
        let reduceMotion = NSWorkspace.shared.accessibilityDisplayShouldReduceMotion
        if phase == 1 {
            palette.accent.setFill()
            for i in 0..<(showsCaptureMeter ? 9 : 0) {
                let shape = CGFloat([0.35, 0.6, 0.85, 0.65, 1, 0.7, 0.9, 0.5, 0.3][i])
                // Amplitude comes only from the recorder, never a fake sine wave.
                let h = 3 + level * 16 * shape
                NSBezierPath(roundedRect: NSRect(x: 49.5 + CGFloat(i) * 6, y: 28-h/2, width: 3, height: h), xRadius: 1.5, yRadius: 1.5).fill()
            }
            if let text = captureTimerText {
                let paragraph = NSMutableParagraphStyle(); paragraph.alignment = .center
                (text as NSString).draw(in: NSRect(x: 40, y: 6, width: 70, height: 12), withAttributes: [.font: NSFont.monospacedDigitSystemFont(ofSize: 9, weight: .medium), .foregroundColor: palette.text, .paragraphStyle: paragraph])
            } else if showsStartupIndicator {
                // Pending is neither fake listening bars nor an elapsed recording clock.
                palette.text.withAlphaComponent(0.65).setStroke()
                let arc = NSBezierPath()
                let angle: CGFloat = reduceMotion ? 0 : -tick * 12
                arc.appendArc(withCenter: startupIndicatorCenter, radius: 5, startAngle: angle, endAngle: angle + 260)
                arc.lineWidth = 1.5; arc.lineCapStyle = .round; arc.stroke()
            }
        } else if phase == 2 {
            for i in 0..<3 {
                let breath = reduceMotion ? 1 : 0.75 + 0.25 * (0.5 + 0.5 * sin(tick / 30 * 2 * .pi / 1.4 - CGFloat(i) * 0.8))
                palette.text.withAlphaComponent(breath).setFill()
                NSBezierPath(ovalIn: NSRect(x: capsule.midX - 12 + CGFloat(i) * 10, y: capsule.midY - 2, width: 4, height: 4)).fill()
            }
        } else {
            let text = phase == 4 ? "No speech" : phase == 5 ? "Copied" : "Needs attention\nOpen HandsFree"
            let paragraph = NSMutableParagraphStyle(); paragraph.alignment = .center
            let x: CGFloat = 9
            let height: CGFloat = phase == 4 || phase == 5 ? 14 : 28
            (text as NSString).draw(in: NSRect(x: x, y: (bounds.height-height)/2, width: bounds.width-x-9, height: height), withAttributes: [.font: NSFont.systemFont(ofSize: 10.5, weight: .medium), .foregroundColor: palette.text, .paragraphStyle: paragraph])
        }
    }
}

@_cdecl("hf_permissions") public func permissions() -> Int32 {
    var value: Int32 = 0
    if AVCaptureDevice.authorizationStatus(for: .audio) == .authorized { value |= 1 }
    if AXIsProcessTrusted() { value |= 2 }
    if CGPreflightListenEventAccess() { value |= 4 }
    return value
}
// AVAuthorizationStatus: 0 not determined, 1 restricted, 2 denied, 3 authorized.
@_cdecl("hf_microphone_status") public func microphoneStatus() -> Int32 {
    Int32(AVCaptureDevice.authorizationStatus(for: .audio).rawValue)
}
@_cdecl("hf_request_microphone") public func requestMicrophone() {
    main {
        NSApp.activate(ignoringOtherApps: true)
        if AVCaptureDevice.authorizationStatus(for: .audio) == .denied {
            if let url = URL(string: "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone") { NSWorkspace.shared.open(url) }
        } else {
            AVCaptureDevice.requestAccess(for: .audio) { _ in }
        }
    }
}
@_cdecl("hf_request_accessibility") public func requestAccessibility() {
    main {
        guard !AXIsProcessTrusted() else { return }
        NSApp.activate(ignoringOtherApps: true)
        let options = [kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String: true] as CFDictionary
        _ = AXIsProcessTrustedWithOptions(options)
        if let url = URL(string: "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility") { NSWorkspace.shared.open(url) }
    }
}
@_cdecl("hf_request_permissions") public func requestPermissions() {
    main {
        if !AXIsProcessTrusted() { requestAccessibility() }
        else if !CGPreflightListenEventAccess() {
            _ = CGRequestListenEventAccess()
            if let url = URL(string: "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent") { NSWorkspace.shared.open(url) }
        }
    }
}
@_cdecl("hf_keyboard") public func keyboard() {
    main { if let url = URL(string: "x-apple.systempreferences:com.apple.Keyboard-Settings.extension") { NSWorkspace.shared.open(url) } }
}

@_cdecl("hf_hook") public func hook(_ cb: @escaping @convention(c) (Int32) -> Void) -> Bool {
    main {
        callback = cb
        if activationObserver == nil {
            activationObserver = NSWorkspace.shared.notificationCenter.addObserver(forName: NSWorkspace.didActivateApplicationNotification, object: nil, queue: .main) { _ in
                wakeListener.handoffRevision &+= 1; wakeListener.stop(); voiceTarget = nil
                interruptHoldFocus()
                if deliverySession?.compatibility == true { deliverySession?.interrupted = true }
            }
        }
        // A retained port is not proof of permission or a live event stream.
        // Updates/revocation can leave it invalid or disabled indefinitely.
        guard CGPreflightListenEventAccess() else { removeHook(); hookReason = 2; return false }
        if let t = tap {
            if CFMachPortIsValid(t) {
                if !CGEvent.tapIsEnabled(tap: t) { callback?(6); CGEvent.tapEnable(tap: t, enable: true) }
                if CGEvent.tapIsEnabled(tap: t) { hookReason = 1; return true }
            }
            removeHook()
        }
        resetHold()
        let mask = (1 << CGEventType.flagsChanged.rawValue) | (1 << CGEventType.keyDown.rawValue) | (1 << CGEventType.keyUp.rawValue) | (1 << CGEventType.leftMouseDown.rawValue) | (1 << CGEventType.rightMouseDown.rawValue) | (1 << CGEventType.otherMouseDown.rawValue) | (1 << CGEventType.scrollWheel.rawValue)
        tap = CGEvent.tapCreate(tap: .cgSessionEventTap, place: .headInsertEventTap, options: .listenOnly, eventsOfInterest: CGEventMask(mask), callback: { _, type, event, _ in
            if type == .tapDisabledByTimeout || type == .tapDisabledByUserInput {
                resetHold()
                shortcutDown = false
                if let t = tap { CGEvent.tapEnable(tap: t, enable: true) }
                callback?(6) // Reset a gesture whose release may have been lost.
            } else if Date() < captureUntil {
                resetHold()
                return Unmanaged.passUnretained(event)
            } else if pushToTalk {
                holdEvent(type, event)
            } else if type == .keyUp {
                if event.getIntegerValueField(.keyboardEventKeycode) == shortcutCode { shortcutDown = false }
            } else if type == .flagsChanged && shortcutCode == 63 {
                let code = event.getIntegerValueField(.keyboardEventKeycode)
                let others: CGEventFlags = [.maskShift, .maskControl, .maskAlternate, .maskCommand]
                if code == 63 {
                    let down = event.flags.contains(.maskSecondaryFn)
                    if let edge = fnReceipt.key(down: down, valid: event.flags.intersection(others).isEmpty && shortcutAllowed()) {
                        if edge == 1 { freezeShortcutTarget(); fnTicket = shortcutTicket }
                        currentShortcutTicket = fnTicket
                        callback?(edge)
                    }
                    if !event.flags.intersection(others).isEmpty { callback?(3) }
                }
                else { callback?(3) } // Caps Lock and other modifier-only chords.
            } else if type == .keyDown {
                callback?(3)
                let code = event.getIntegerValueField(.keyboardEventKeycode)
                if code == 53 { callback?(4) }
                if shortcutCode != 63 {
                    var mods: UInt32 = 0
                    for (flag, bit): (CGEventFlags, UInt32) in [(.maskControl, 1), (.maskAlternate, 2), (.maskShift, 4), (.maskCommand, 8)] {
                        if event.flags.contains(flag) { mods |= bit }
                    }
                    // Caps Lock does not change physical bindings. Fn does.
                    if !event.flags.contains(.maskSecondaryFn) && ShortcutPolicy.matches(code: code, modifiers: mods, expectedCode: shortcutCode, expectedModifiers: shortcutModifiers, repeatEvent: event.getIntegerValueField(.keyboardEventAutorepeat) != 0, alreadyDown: shortcutDown) {
                        shortcutDown = true
                        if shortcutAllowed() {
                            freezeShortcutTarget(); currentShortcutTicket = shortcutTicket
                            callback?(7)
                        }
                    }
                }
            }
            return Unmanaged.passUnretained(event)
        }, userInfo: nil)
        guard let t = tap else { hookReason = 3; return false }
        guard let s = CFMachPortCreateRunLoopSource(kCFAllocatorDefault, t, 0) else { removeHook(); hookReason = 4; return false }
        source = s
        CFRunLoopAddSource(CFRunLoopGetMain(), source, .commonModes)
        CGEvent.tapEnable(tap: t, enable: true)
        let connected = CGEvent.tapIsEnabled(tap: t)
        hookReason = connected ? 1 : 5
        return connected
    }
}

private func removeHook() {
    resetHold()
    if let s = source { CFRunLoopRemoveSource(CFRunLoopGetMain(), s, .commonModes) }
    if let t = tap { CFMachPortInvalidate(t) }
    source = nil; tap = nil
    callback?(6)
}

// Read-only, in-process diagnostic: no prompt, tap creation, audio, or AX values.
// Bits: port present, port valid, event tap enabled. Permissions are hf_permissions.
@_cdecl("hf_hook_state") public func hookState() -> Int32 {
    main {
        guard let t = tap else { return 0 }
        return 1 | (CFMachPortIsValid(t) ? 2 : 0) | (CGEvent.tapIsEnabled(tap: t) ? 4 : 0)
    }
}
@_cdecl("hf_hook_reason") public func hookDiagnosticReason() -> Int32 { main { hookReason } }

// Cached technical metadata only: no AX content, roles, identifiers or app names.
// Target cleanup must preserve the start snapshot for subsequent diagnostics.
private var focusDiagnostics: [String: [[String: Any]]] = [:]
private var safelyMissingFocus: [String: Bool] = [:]
@_cdecl("hf_focus_diagnostic") public func focusDiagnostic(_ buffer: UnsafeMutablePointer<UInt8>?, _ capacity: Int32) -> Int32 {
    main {
        guard let buffer, let data = try? JSONSerialization.data(withJSONObject: focusDiagnostics),
              data.count <= Int(capacity) else { return 0 }
        data.copyBytes(to: buffer, count: data.count)
        return Int32(data.count)
    }
}
private func focused(_ pid: pid_t, stage: String) -> AXUIElement? {
    var events: [[String: Any]] = []
    var safelyMissing = true
    defer { focusDiagnostics[stage] = events; safelyMissingFocus[stage] = safelyMissing && !events.isEmpty }
    guard pid > 0, pid != ProcessInfo.processInfo.processIdentifier else {
        safelyMissing = false
        events.append(["source": "guard", "outcome": "invalid_or_own_application", "trusted": AXIsProcessTrusted()]); return nil
    }
    return resolveFocus(trusted: { AXIsProcessTrusted() }, foregroundMatches: {
        NSWorkspace.shared.frontmostApplication?.processIdentifier == pid
    }, query: { systemwide in
        var value: CFTypeRef?
        let root = systemwide ? AXUIElementCreateSystemWide() : AXUIElementCreateApplication(pid)
        let error = AXUIElementCopyAttributeValue(root, kAXFocusedUIElementAttribute as CFString, &value)
        func failure(_ name: String) -> FocusLookup<AXUIElement> {
            FocusLookup(element: nil, error: error.rawValue, classification: name)
        }
        guard error == .success else {
            switch error {
            case .apiDisabled: return failure("api_disabled")
            case .noValue: return failure("no_value")
            case .attributeUnsupported: return failure("attribute_unsupported")
            case .cannotComplete: return failure("cannot_complete")
            default: return failure("ax_error")
            }
        }
        guard let value else { return failure("nil_value") }
        guard CFGetTypeID(value) == AXUIElementGetTypeID() else { return failure("wrong_type") }
        let element = value as! AXUIElement
        var owner: pid_t = 0
        let ownerError = AXUIElementGetPid(element, &owner)
        guard ownerError == .success else {
            return FocusLookup(element: nil, error: ownerError.rawValue, classification: "pid_query_failed")
        }
        guard owner == pid else { return failure("pid_mismatch") }
        return FocusLookup(element: element, error: error.rawValue, classification: "valid")
    }, equal: { CFEqual($0, $1) }, report: { source, lookup in
        if let lookup { if !lookup.mayFallback { safelyMissing = false } }
        else { safelyMissing = false }
        var event: [String: Any] = ["source": lookup == nil ? "guard" : source, "trusted": AXIsProcessTrusted()]
        if let lookup {
            event["ax_error"] = lookup.error; event["outcome"] = lookup.classification
            if lookup.classification == "valid" { event["pid_matches"] = true }
            if lookup.classification == "pid_mismatch" { event["pid_matches"] = false }
        } else { event["outcome"] = source }
        events.append(event)
    })
}
private func attribute(_ element: AXUIElement, _ name: String) -> String? {
    var value: CFTypeRef?
    guard AXUIElementCopyAttributeValue(element, name as CFString, &value) == .success else { return nil }
    return value as? String
}
private func booleanAttribute(_ element: AXUIElement, _ name: String) -> Bool? {
    var value: CFTypeRef?
    guard AXUIElementCopyAttributeValue(element, name as CFString, &value) == .success else { return nil }
    return value as? Bool
}
private func fieldStatus(_ element: AXUIElement) -> PasteResult {
    // Some editors focus an inner text element of a secure field. Never broaden
    // support based on writable text without first inspecting its ancestors.
    var node = element
    var ancestryChecked = false
    for _ in 0..<32 {
        var subrole: CFTypeRef?
        let subroleResult = AXUIElementCopyAttributeValue(node, kAXSubroleAttribute as CFString, &subrole)
        guard subroleResult == .success || subroleResult == .attributeUnsupported || subroleResult == .noValue else { return .unsupportedField }
        if subrole as? String == kAXSecureTextFieldSubrole { return .secureField }
        if attribute(node, kAXRoleAttribute) == kAXApplicationRole { ancestryChecked = true; break }
        var parent: CFTypeRef?
        let result = AXUIElementCopyAttributeValue(node, kAXParentAttribute as CFString, &parent)
        if result == .noValue || result == .attributeUnsupported { ancestryChecked = true; break }
        guard result == .success, let p = parent, CFGetTypeID(p) == AXUIElementGetTypeID() else { return .unsupportedField }
        node = p as! AXUIElement
    }
    guard ancestryChecked else { return .unsupportedField }
    let role = attribute(element, kAXRoleAttribute) ?? ""
    var writable = DarwinBoolean(false)
    let canSetText = AXUIElementIsAttributeSettable(element, kAXSelectedTextAttribute as CFString, &writable) == .success && writable.boolValue
    return fieldPolicy(secure: false,
                       enabled: booleanAttribute(element, kAXEnabledAttribute) != false,
                       explicitlyReadOnly: booleanAttribute(element, "AXEditable") == false,
                       standardTextRole: [kAXTextFieldRole, kAXTextAreaRole, kAXComboBoxRole].contains(role),
                       selectedTextWritable: canSetText)
}
private func clearTarget() {
    if let observer = focusObserver { CFRunLoopRemoveSource(CFRunLoopGetMain(), AXObserverGetRunLoopSource(observer), .commonModes) }
    focusObserver = nil
    target = nil; targetWindow = nil; targetPID = 0; targetFailure = .originalFocusUnavailable
    voiceDeliveryGeneration = nil
}
private func focusedWindow(_ pid: pid_t) -> AXUIElement? {
    guard pid > 0, pid != ProcessInfo.processInfo.processIdentifier, AXIsProcessTrusted(),
          NSWorkspace.shared.frontmostApplication?.processIdentifier == pid else { return nil }
    var value: CFTypeRef?
    guard AXUIElementCopyAttributeValue(AXUIElementCreateApplication(pid), kAXFocusedWindowAttribute as CFString, &value) == .success,
          let value, CFGetTypeID(value) == AXUIElementGetTypeID() else { return nil }
    let window = value as! AXUIElement
    var owner: pid_t = 0
    guard AXUIElementGetPid(window, &owner) == .success, owner == pid,
          attribute(window, kAXRoleAttribute) == kAXWindowRole else { return nil }
    return window
}
private func observeTargetFocus() {
    guard pushToTalk || deliverySession?.compatibility == true, targetPID != 0 else { return }
    var observer: AXObserver?
    guard AXObserverCreate(targetPID, { observer, _, notification, _ in
        guard let current = focusObserver, CFEqual(current, observer) else { return }
        if notification as String == kAXFocusedWindowChangedNotification {
            deliverySession?.interrupted = true
        } else { interruptHoldFocus() }
    }, &observer) == .success, let observer else { return }
    let application = AXUIElementCreateApplication(targetPID)
    if pushToTalk { _ = AXObserverAddNotification(observer, application, kAXFocusedUIElementChangedNotification as CFString, nil) }
    if deliverySession?.compatibility == true {
        let windowWatch = AXObserverAddNotification(observer, application, kAXFocusedWindowChangedNotification as CFString, nil) == .success
        deliverySession?.watchingWindow = windowWatch && activationObserver != nil
    }
    focusObserver = observer
    CFRunLoopAddSource(CFRunLoopGetMain(), AXObserverGetRunLoopSource(observer), .commonModes)
}
@_cdecl("hf_discard_target") public func discardTarget() { main { clearTarget() } }
private func validateTarget() -> PasteResult {
    if !AXIsProcessTrusted() {
        focusDiagnostics["current"] = [["source": "guard", "outcome": "untrusted", "trusted": false]]
        return .accessibilityDenied
    }
    if targetFailure != .sent { return targetFailure }
    guard targetPID != 0, let original = target else { return .originalFocusUnavailable }
    guard NSWorkspace.shared.frontmostApplication?.processIdentifier == targetPID else {
        focusDiagnostics["current"] = [["source": "guard", "outcome": "application_changed", "trusted": true]]
        return .applicationChanged
    }
    guard let now = focused(targetPID, stage: "current") else { return .currentFocusUnavailable }
    // Do NOT fall back to PID, role, title, coordinates, or AXIdentifier: these
    // cannot establish that a recreated element is the original text field.
    guard CFEqual(original, now) else { return .fieldChanged }
    return fieldStatus(now)
}

private func validateDelivery() -> PasteResult {
    if voiceDeliveryGeneration != nil && IsSecureEventInputEnabled() { return .secureField }
    let strict = validateTarget()
    if voiceDeliveryGeneration != nil && IsSecureEventInputEnabled() { return .secureField }
    guard let session = deliverySession, session.compatibility,
          strict == .originalFocusUnavailable || strict == .currentFocusUnavailable else { return strict }
    let eligible = resolveCompatibility(session: session, failure: strict, originalWindow: targetWindow,
        trusted: { AXIsProcessTrusted() }, foregroundMatches: {
            targetPID > 0 && targetPID != ProcessInfo.processInfo.processIdentifier && NSWorkspace.shared.frontmostApplication?.processIdentifier == targetPID
        }, focusedWindow: { focusedWindow(targetPID) }, equal: { CFEqual($0, $1) },
        secureInput: { IsSecureEventInputEnabled() }, currentField: {
            let current = focused(targetPID, stage: "current")
            if let original = target, let current, !CFEqual(original, current) { return (.fieldChanged, false) }
            return (current.map { fieldStatus($0) }, safelyMissingFocus["current"] == true)
        })
    // AX calls can service application/observer work. A value snapshot must not
    // erase an interruption or session replacement observed during validation.
    guard eligible, let live = deliverySession, live.generation == session.generation,
          live.epoch == session.epoch, !live.interrupted, !live.attempted else { return strict }
    return .sent
}

@_cdecl("hf_record") public func record(_ generation: UInt64, _ epoch: UInt64, _ practice: Bool, _ receipt: UInt64, _ microphoneUID: UnsafePointer<CChar>?, _ limit: UInt32, _ elapsed: @escaping @convention(c) (UInt64, UInt64) -> Double, _ allowed: @escaping @convention(c) (UInt64) -> Bool, _ sink: @escaping @convention(c) (UInt64, UInt64, UnsafePointer<Float>?, Int32) -> Void, _ voice: Bool) -> Bool {
    guard allowed(epoch), retireWakeForRecording(clearReceipt: false) else { return false }
    let uid = microphoneUID.map { String(cString: $0) }
    return main {
        guard allowed(epoch) else { return false }
        guard permissions() & 3 == 3, recorder == nil else { return false }
        guard deliverySession.map({ generation > $0.generation }) ?? true else { return false }
        let foreground = NSWorkspace.shared.frontmostApplication
        let initial = ShortcutTarget(pid: foreground?.processIdentifier ?? 0, bundle: foreground?.bundleIdentifier)
        let acceptedTarget = shortcutTargets.removeValue(forKey: receipt)
        let voiceField = voice && voiceTarget?.ticket == receipt ? voiceTarget?.field : nil
        if voice { voiceTarget = nil; guard voiceField != nil, !IsSecureEventInputEnabled() else { return false } }
        func admissionAllowed() -> Bool {
            let live = NSWorkspace.shared.frontmostApplication
            let identity = ShortcutTarget(pid: live?.processIdentifier ?? 0, bundle: live?.bundleIdentifier)
            // Explicit Start test has no receipt. A shortcut has immutable receipt
            // identity; neither queued work nor reentrant AX can substitute focus.
            return initial == identity && workflow.admits(practice: practice, shortcut: receipt != 0,
                received: acceptedTarget, live: identity, ownPID: ProcessInfo.processInfo.processIdentifier)
        }
        guard admissionAllowed() else { return false }
        guard wakeListener.capture == nil else { return false }
        clearTarget()
        deliverySession = DeliverySession(generation: generation, epoch: epoch, compatibility: compatibilityEnabled && !voice)
        if voice { voiceDeliveryGeneration = generation }
        focusDiagnostics = [:]
        targetPID = NSWorkspace.shared.frontmostApplication?.processIdentifier ?? 0
        if compatibilityEnabled { targetWindow = focusedWindow(targetPID) }
        target = focused(targetPID, stage: "start")
        if voice {
            guard let voiceField, let target, CFEqual(voiceField, target), fieldStatus(target) == .sent else { clearTarget(); return false }
        }
        deliverySession?.originalFocusMissing = safelyMissingFocus["start"] == true
        if targetPID == 0 { targetFailure = .noApplication }
        else if targetPID == ProcessInfo.processInfo.processIdentifier { targetFailure = .ownApplication }
        else if let original = target {
            switch fieldStatus(original) {
            case .secureField: targetFailure = .originalSecureField
            case .unsupportedField: targetFailure = .originalUnsupportedField
            case .disabledField: targetFailure = .originalDisabledField
            default: targetFailure = .sent
            }
        }
        if compatibilityEnabled && IsSecureEventInputEnabled() { targetFailure = .originalSecureField }
        observeTargetFocus()
        do {
            // AX resolution can reenter the main runloop. Freeze admission only
            // after its final identity/policy recheck, before engine construction.
            guard admissionAllowed() else { clearTarget(); return false }
            guard allowed(epoch), startGate?(generation) ?? true else { clearTarget(); return false }
            endCue?.stop()
            let profile = cueProfile, volume = cueVolume
            let sessionSounds = soundsEnabled && volume > 0
            // Metadata only: failure affects the later completion cue, not input.
            let outputUID = sessionSounds ? (try? Microphones.string(SessionCueOutput.defaultDevice(), kAudioDevicePropertyDeviceUID)) : nil
            let gate = startGate
            let r = AudioSession(generation: generation, epoch: epoch, sounds: sessionSounds,
                authorized: { allowed(epoch) && (gate?(generation) ?? true) }, epochAllowed: { allowed(epoch) }, failure: {
                    sink(generation, epoch, nil, -1)
                }, retired: { session in
                    main {
                        if recorder === session {
                            // Retain bounded metadata for status after teardown.
                            lastAudioObservation = recorder?.snapshot()
                            recorder = nil
                        }
                    }
                })
            recorder = r
            recordingLimit = limit
            recordingElapsed = { [weak r] in
                guard let r, recorder === r, allowed(epoch) else { return 0 }
                return elapsed(generation, epoch)
            }
            audioBusy = true
            lastAudioGeneration = generation; lastAudioEpoch = epoch; lastAudioObservation = nil
            r.start(factory: productionAudioFactory(session: r, generation: generation, epoch: epoch,
                uid: uid, profile: profile, volume: volume, sounds: sessionSounds, outputUID: outputUID,
                allowed: { allowed(epoch) }, authorized: { allowed(epoch) && (gate?(generation) ?? true) }, sink: sink))
            return true
        }
    }
}
// Metadata-only observation of this exact generation. Never waits on the audio
// owner, constructs an engine, prompts, or infers readiness from cue playback.
@_cdecl("hf_audio_status") public func audioStatus(_ generation: UInt64, _ epoch: UInt64, _ buffer: UnsafeMutablePointer<UInt8>?, _ capacity: Int32) -> Int32 {
    main {
        guard generation == lastAudioGeneration, epoch == lastAudioEpoch,
              let snapshot = recorder?.snapshot() ?? lastAudioObservation,
              let data = try? JSONEncoder().encode(snapshot), let buffer,
              capacity > data.count else { return 0 }
        data.copyBytes(to: buffer, count: data.count); buffer[data.count] = 0
        return Int32(data.count)
    }
}
// Observation only: reuse the one explicitly started capture. Never create an engine.
@_cdecl("hf_input_level") public func inputLevel(_ generation: UInt64, _ epoch: UInt64, _ allowed: @convention(c) (UInt64) -> Bool) -> Float {
    main {
        guard allowed(epoch), NSApp.isActive, NSApp.keyWindow?.isVisible == true,
              permissions() & 7 == 7, let r = recorder, r.isRecording,
              r.generation == generation, r.epoch == epoch else { return -1 }
        let db = r.level()
        guard allowed(epoch), db.isFinite else { return -1 }
        return min(1, max(0, (db + 60) / 60))
    }
}
@_cdecl("hf_stop") public func stop() {
    // Stopping capture is not cancellation: inference still needs the original
    // target. Discard explicitly only on cancel, failure, empty result, or paste.
    let session = main { recorder }
    session?.stop()
}
// Only explicit normal Finish/toggle/limit calls this, never generic teardown.
@_cdecl("hf_finish") public func finish(_ epoch: UInt64, _ allowed: @convention(c) (UInt64) -> Bool) {
    let session = main { recorder?.epoch == epoch ? recorder : nil }
    if allowed(epoch) { session?.finish() } else { session?.cancel() }
}
@_cdecl("hf_cancel_audio") public func cancelAudio() {
    main { recorder?.cancel(); endCue?.stop() }
}
@_cdecl("hf_overlay") public func overlay(_ phase: Int32) {
    main {
        audioBusy = phase == 1 || phase == 2
        overlayGeneration += 1
        let generation = overlayGeneration
        meter?.invalidate(); meter = nil
        if phase != 1 { recordingElapsed = nil }
        if phase == 0 { panel?.orderOut(nil); return }
        if panel == nil {
            let p = OverlayPanel(contentRect: NSRect(origin: .zero, size: CapsuleGeometry.size), styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: false)
            p.level = .floating; p.isOpaque = false; p.backgroundColor = .clear; p.hasShadow = true
            p.becomesKeyOnlyIfNeeded = true
            p.hidesOnDeactivate = false; p.ignoresMouseEvents = false
            p.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .ignoresCycle]
            let v = PillView(frame: NSRect(origin: .zero, size: CapsuleGeometry.size))
            p.contentView = v; panel = p; pill = v
        }
        // Preserve the recording screen even if the pointer moves before inference.
        if phase != 2 || panel?.isVisible != true {
            let screen = NSScreen.screens.first(where: { NSMouseInRect(NSEvent.mouseLocation, $0.frame, false) }) ?? NSScreen.main
            if let frame = screen?.visibleFrame, let p = panel { p.setFrameOrigin(NSPoint(x: frame.midX - p.frame.width / 2, y: frame.minY + 24)) }
        }
        // The backing window stays fixed to avoid clipping during the shrink;
        // its transparent area never intercepts clicks while processing.
        panel?.ignoresMouseEvents = phase == 2
        let audioSession = recorder
        pill?.audioReady = audioSession?.snapshot().audioReady ?? false
        pill?.setPhase(Int(phase)); pill?.level = 0; pill?.elapsed = 0; pill?.limit = recordingLimit; pill?.needsDisplay = true
        panel?.orderFrontRegardless()
        if phase == 1 || phase == 2 {
            meter = Timer.scheduledTimer(withTimeInterval: 1.0/30.0, repeats: true) { timer in
                guard overlayGeneration == generation else { timer.invalidate(); return }
                if phase == 1 {
                    guard recorder === audioSession else { timer.invalidate(); return }
                    pill?.audioReady = audioSession?.snapshot().audioReady ?? false
                    let db = audioSession?.level() ?? -60
                    pill?.level = CGFloat(max(0, min(1, (db + 55) / 45)))
                    pill?.elapsed = recordingElapsed?() ?? 0
                    if let pill { pill.setAccessibilityValue(PillView.timerText(elapsed: pill.elapsed, limit: pill.limit)) }
                } else if NSWorkspace.shared.accessibilityDisplayShouldReduceMotion {
                    pill?.needsDisplay = true; timer.invalidate(); meter = nil; return
                }
                pill?.tick += 1; pill?.needsDisplay = true
            }
        }
        if phase == 3 || phase == 4 || phase == 5 {
            DispatchQueue.main.asyncAfter(deadline: .now() + (phase == 4 ? 3 : 5)) {
                if overlayGeneration == generation { overlay(0) }
            }
        }
    }
}

// Strict delivery requires exact AX field identity; opt-in compatibility only
// relaxes missing-field proof, retaining actual app/window identity and guards.
// Clipboard is restored only if nobody changed it during the paste interval.
@_cdecl("hf_paste_generation") public func paste(_ text: UnsafePointer<CChar>, _ generation: UInt64, _ epoch: UInt64, _ allowed: @convention(c) (UInt64) -> Bool) -> Int32 {
    let value = String(cString: text)
    return main {
        guard allowed(epoch) else { return PasteResult.cancelled.rawValue }
        guard let session = deliverySession, session.generation == generation, session.epoch == epoch else { return PasteResult.cancelled.rawValue }
        guard !session.attempted else { return PasteResult.submissionUncertain.rawValue }
        defer {
            if deliverySession?.generation == generation && deliverySession?.epoch == epoch { clearTarget() }
        }
        // Lock-free Rust callback: cancellation is observable even when its
        // FIFO cleanup is blocked by inference's state lock / main.sync wait.
        guard allowed(epoch) else { return PasteResult.cancelled.rawValue }
        let validation = validateDelivery()
        guard validation == .sent else { return validation.rawValue }
        // Finish an earlier owned paste before saving a new clipboard snapshot.
        restoreClipboard?(); restoreClipboard = nil
        clipboardGeneration += 1
        let token = clipboardGeneration
        let board = NSPasteboard.general
        let saved = board.pasteboardItems?.map { item -> NSPasteboardItem in
            let copy = NSPasteboardItem()
            for type in item.types { if let data = item.data(forType: type) { copy.setData(data, forType: type) } }
            return copy
        } ?? []
        // Reading promised clipboard data can run another app. Revalidate after
        // snapshotting, before publishing the transcript or sending any event.
        let revalidation = validateDelivery()
        guard revalidation == .sent else { return revalidation.rawValue }
        guard allowed(epoch) else { return PasteResult.cancelled.rawValue }
        let cleared = board.clearContents()
        guard allowed(epoch) else {
            if board.changeCount == cleared { board.writeObjects(saved) }
            return PasteResult.cancelled.rawValue
        }
        guard board.setString(value, forType: .string) else {
            board.clearContents(); board.writeObjects(saved)
            return PasteResult.clipboardFailed.rawValue
        }
        let clipboardVersion = board.changeCount
        guard let down = CGEvent(keyboardEventSource: nil, virtualKey: 9, keyDown: true), let up = CGEvent(keyboardEventSource: nil, virtualKey: 9, keyDown: false) else {
            if board.changeCount == clipboardVersion { board.clearContents(); board.writeObjects(saved) }
            return PasteResult.eventCreationFailed.rawValue
        }
        let finalValidation = validateDelivery()
        guard finalValidation == .sent else {
            if board.changeCount == clipboardVersion { board.clearContents(); board.writeObjects(saved) }
            return finalValidation.rawValue
        }
        down.flags = .maskCommand; up.flags = .maskCommand
        guard allowed(epoch) else {
            if board.changeCount == clipboardVersion { board.clearContents(); board.writeObjects(saved) }
            return PasteResult.cancelled.rawValue
        }
        // Target the validated PID, not a global event that could reach a newly
        // frontmost app. Focus within that app still requires manual verification.
        guard deliverySession?.claim(generation: generation, epoch: epoch) == true else {
            if board.changeCount == clipboardVersion { board.clearContents(); board.writeObjects(saved) }
            return PasteResult.submissionUncertain.rawValue
        }
        down.postToPid(targetPID)
        // Always release the key, even if cancellation arrives after key-down.
        up.postToPid(targetPID)
        schedulePasteRestore(board: board, saved: saved, generation: clipboardVersion, token: token)
        return PasteResult.sent.rawValue
    }
}
// Shared with the permission-free delivery harness; production calls this only
// after a Paste shortcut has actually been submitted.
func schedulePasteRestore(board: NSPasteboard, saved: [NSPasteboardItem], generation: Int, token: Int? = nil) {
    let ownedToken = token ?? clipboardGeneration
    restoreClipboard = {
        if board.changeCount == generation { board.clearContents(); board.writeObjects(saved) }
    }
    DispatchQueue.main.asyncAfter(deadline: .now() + 1.0) {
        if clipboardGeneration == ownedToken { restoreClipboard?(); restoreClipboard = nil }
    }
}
@_cdecl("hf_copy") public func copyText(_ text: UnsafePointer<CChar>) {
    let value = String(cString: text)
    main { _ = publishCopy(value, board: .general, allowed: { true }) }
}

// Explicit, lasting clipboard replacement, never a paste or an AX content read.
// Manual Copy shares this path so an older paste timer cannot clobber it.
func publishCopy(_ value: String, board: NSPasteboard, allowed: () -> Bool) -> Int32 {
    guard allowed() else { return PasteResult.cancelled.rawValue }
    guard !value.isEmpty else { return PasteResult.clipboardFailed.rawValue }
    let saved = board.pasteboardItems?.map { item -> NSPasteboardItem in
        let copy = NSPasteboardItem()
        for type in item.types { if let data = item.data(forType: type) { copy.setData(data, forType: type) } }
        return copy
    } ?? []
    guard allowed() else { return PasteResult.cancelled.rawValue }
    let cleared = board.clearContents()
    guard allowed() else {
        if board.changeCount == cleared { board.writeObjects(saved) }
        return PasteResult.cancelled.rawValue
    }
    guard board.setString(value, forType: .string) else {
        if board.changeCount == cleared { board.writeObjects(saved) }
        return PasteResult.clipboardFailed.rawValue
    }
    clipboardGeneration += 1
    restoreClipboard = nil
    return PasteResult.sent.rawValue
}

@_cdecl("hf_copy_fallback") public func copyFallback(_ text: UnsafePointer<CChar>, _ epoch: UInt64, _ allowed: @convention(c) (UInt64) -> Bool) -> Int32 {
    let value = String(cString: text)
    return main { publishCopy(value, board: .general, allowed: { allowed(epoch) }) }
}
@_cdecl("hf_cleanup") public func cleanup() {
    main {
        wakeListener.timer?.invalidate(); wakeListener.timer = nil; wakeListener.stop(); voiceTarget = nil
        restoreClipboard?(); restoreClipboard = nil
        // Quit may originate on AppKit. Revoke immediately, never wait for an
        // in-flight OS call on main; the exact-owner retirement clears recorder.
        recorder?.cancel(); clearTarget()
        endCue?.stop()
        meter?.invalidate(); meter = nil; panel?.orderOut(nil)
        if let t = tap { CGEvent.tapEnable(tap: t, enable: false); CFMachPortInvalidate(t) }
        if let s = source { CFRunLoopRemoveSource(CFRunLoopGetMain(), s, .commonModes) }
        tap = nil; source = nil
    }
}
