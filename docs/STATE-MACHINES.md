# State ownership and transition contracts

## Decision

Keep **small, separately owned machines**, not one global FSM or a new framework.
Make the observation contracts, action policies, side-effect boundaries and
verification paths explicit. Preserve the existing Rust FIFO, generation/epoch
gates, native main-thread ownership and streaming teardown barriers.

This is the smallest useful improvement for all three audiences:

- **UX:** coherent action eligibility, no backward installer progress, actionable
  failure instead of silently accepting an unknown updater phase; keyboard and
  confirmation behavior remain covered by the existing browser smoke.
- **Developer experience:** exhaustive TypeScript phase unions, one frontend
  phase-policy table, real Rust/TypeScript policy agreement tests, targeted tests
  without microphone, permissions, packages or models.
- **Agent experience:** [source-linked machine inventory](state-machines.json)
  with searchable owners, state encoding, conceptual events, dependency edges,
  invariants and verification entry points. No inference from a single phase or
  an undocumented collection of booleans is required.

The inventory covers app-owned runtime code, retained Windows adapters and the
supporting website/release tools. It is a reviewed map of **machine families**;
some entries contain orthogonal submachines (for example an audio engine and its
converter queue). Conceptual state/event names are summaries, not new serialized
values. Dependency internals and every possible product of flags are not claimed
to be exhaustively modeled. Anchor checks keep references fresh; they cannot
prove discovery completeness or runtime correctness on an untested OS.

## The important boundaries

The explicit release-smoke controller is separate from normal application startup:
only the exact `--release-smoke` CLI may enter it, before hooks/plugins/models.
Its injected effects drive the same production audio factory through three
PCM-backed finishes and a first-PCM cancellation, independent watchdogs and full
retirement. It grants no paste, inference, settings or permission authority.
Native and JavaScript smoke gates accept one preparation without reconciliation
facts, or exactly two with the production preparation owner's complete typed-change,
healthy-first-retirement, same-engine/preaccept and successful-second certificate.
Missing/contradictory facts or additional attempts fail closed; this never grants
runtime restart or changes exact-candidate evidence/freshness requirements.
Publication evidence is a different fail-closed policy: every release audit mode
requires a fresh exact-source/artifact/signature/OS receipt; packaging can precede
evidence, but publication cannot. CI, hardware smoke, installed dictation and OTA
remain separate gates. See RELEASING for the conservative instance guard and its
older-binary concurrent-launch limitation.

Wake listening uses the same input owner, but its retirement does not require a
successful recording. A revoked preparation can release the microphone slot only
after its producer is closed, cleanup succeeds, the engine reports stopped, and
the previous engine is released. AppKit requests retirement asynchronously and
never waits for the hardware owner; the off-main recording FIFO waits briefly
and refuses admission if certification has not arrived. A deferred voice handoff
rechecks cancellation, foreground and the exact field. This does not change
release-smoke requirements.

The top-right product-status dialog is an observation/recovery surface, not a new
native lifecycle. Opening it uses the existing modal Practice-context revocation;
closing can re-establish eligibility but never starts capture. Permission/download/
device changes require explicit actions and retain their existing native guards.
Failure details remain distinct from setup readiness; disconnected status is unknown.
Dismissal restores the visible status trigger; the explicit Private test action
instead returns to Home and focuses its editor, without removing it from Tab order.
This focus-return intent owns no capture lease. An observed unavailable saved input
cannot paint green Ready or enable the Record action; metadata never proves capture.

1. **Observation is not authorization.** `src/state.ts` describes phase-level UI
   eligibility. Rust checks current ownership under its FIFO/locks before effects.
   Native owners recheck permission/focus/cancellation immediately before delivery.
   A button becoming enabled is never a lease to capture, paste or install.
2. **Phase is not lifecycle.** A cancelled streaming worker still owns its slot;
   `processing` includes cancellation acknowledgement. Physical key release does
   not end the focus watch. Practice's completed text retains a token until Clear.
   Update operation progress and its install/quit lease are separate machines.
3. **Epoch, generation and revision are not interchangeable.** Epoch revokes work
   at input receipt; generation identifies a recording; practice token tombstones
   late starts; UI revision discards stale IPC. None may be reset to resurrect work.
4. **Snapshots may skip states.** A reloaded/slow WebView can observe installation
   without seeing its download. Do not reject snapshots using an adjacency-only
   global reducer. Within one active update revision, however, progress cannot
   move `installing` back to `downloading`; the owning invoke reports terminal errors.
5. **Intent precedes effects.** Updates check only on request. Clicking the inline
   Download & update offer is exact-version install consent; it rechecks the feed,
   and any changed offer requires another click. Reset retains its confirmation
   dialog. Practice has no external paste, clipboard or usage route.
   Delivery is once-only, with uncertain submission never converted into a retry.
6. **Commit and observation differ.** Preference transactions apply/persist/rollback;
   usage persists after delivery and reports a separate save error. A green build,
   artifact audit or live feed is not a successful installed-app update/restart.

## Practical navigation

| Problem | Start with inventory IDs | Verify |
| --- | --- | --- |
| Unexpected start/finish/cancel | `dictation`, `cancellation`, `hold-routing`, `fn-tap` | Rust routing/epoch/hold tests |
| Audio truncation or capture after cancel | `native-audio`, `cue-capture-handoff`, `stream-slot`, `audio-queue`, `segmentation-inference` | Native cue tests and streaming Rust tests |
| Lost/stale practice text or dashboard shortcut | `dashboard-context`, `practice-input`, `practice-lease`, `practice-ui` | `tests/practice-input.test.mjs`, `tests/practice.test.mjs`, Rust router/gate tests, browser event integration |
| Wrong field, double paste, clipboard loss | `delivery`, `focus-resolution`, `clipboard` | Permission-free native/focus harnesses; real editor acceptance is separate |
| Shortcut settings race | `shortcut-key-recognizer`, `shortcut-capture`, `preference-transaction`, `native-hook` | `tests/shortcut.test.mjs`, browser smoke |
| Disabled/wrong action | `action-policy`, `preferences-ui`, `permissions-readiness` | Shared policy fixture in Node and Rust |
| Update error or stale offer | `update-operation`, `update-lifecycle`, `updates-ui` | Updater Rust/Node tests, inline browser checks, fresh-process TLS regression, isolated signed install |
| Tray/Dock/reopen behavior | `dashboard-lifecycle` | Native lifecycle tests; installed readiness |
| Pause/exclusions/login/tray Finish | `workflow-admission`, `login-registration` | Synthetic native policy/fake login adapter; Store tests; [workflow IPC](WORKFLOW.md) |
| Paused Windows code | IDs prefixed `windows-` | Preserve code; Mac tests do not establish Windows runtime acceptance |
| Marketing demo/download or release rollout | IDs prefixed `website-` or `release-` | Website/packaging tests; deployment and runtime gates separately |

## Executable contracts

- The dashboard has two content destinations: Home (totals plus private editor)
  and Settings. Visible, focused Home intentionally grants Practice eligibility,
  not recording authority. Settings, blur, modal entry, shortcut capture and update
  installation revoke context and clear ephemeral text/meter/pending input. Late
  receipts cannot revive it; returning Home never starts recording. Legacy tray
  Overview/Practice select Home; Practice also focuses its editor. Native receipt,
  own-app fallback refusal, FIFO, epoch and generation guards remain independent.
  There is no sidebar, brand menu, tab navigation or setup guide. The top-right
  product-status dialog owns explicit recovery; observation never prompts,
  downloads or records. Browser context/race contracts exercise this new boundary.
  See [desktop interface contracts](UI.md) for navigation focus and action layout.

- Appearance is presentation, not readiness or capture authorization. One saved
  `system`/`light`/`dark` preference defaults only its own absent/malformed field.
  Configure serializes writes without cancelling dictation or resetting gestures;
  save failures reconcile readable disk (including post-rename errors). AppKit's
  main-thread app override is set to Aqua/DarkAqua or removed with nil for System,
  with no Rust state lock across native dispatch. The frontend appearance owner
  rejects stale/pending status observations and duplicate writes; only actual
  saved/reconciled status changes the root attribute, never speculative input.
  System's CSS media subscription and native effective appearance remain live.
  See [Appearance](APPEARANCE.md) and the executable controller/native/DOM tests.

- Workflow policy is native-main-thread-owned future admission, not a cancellation
  lease. Receipt checks latch rejected physical input; monotonic bounded tickets
  retain PID/bundle identity through the FIFO and reject changed/unknown/own-app
  external targets before engine construction. Explicit practice remains available
  while paused; shortcut practice carries its native receipt. Successful native
  admission freezes workflow eligibility through cue wait. Store merges/exclusion
  publication use Configure without gesture resets or cancellation, and reconcile
  readable disk after potentially post-rename save failure. Login status/effects
  belong solely to main-thread ServiceManagement, never a competing saved boolean.
  Physical hold mouse-down interruption exempts only the capsule's left-click
  controls and visible own-process status-item/menu window frames (event coordinates
  converted to AppKit space), including during accepted cue wait. External clicks
  still cancel; activation/AX/security focus surveillance is not relaxed. Injected
  production-router tests cover this distinction; actual AppKit menu-window
  publication/event ordering and hardware tray acceptance remain separate gates.

- `src/workflow.ts` owns independent pause/login/exclusion/app-list pending flags
  and coalesced status reads. Any write invalidates older snapshots; write replies
  merge only their owned field, preserving concurrent independent edits. Settings
  pause observe actual native state (including tray changes).
  Login approval is not enabled; failed requests restore observed selections.
  Running apps are metadata-only, loaded on Settings open or explicit Refresh,
  never by status polling. Saved absent bundle IDs remain removable. Installer
  eligibility is UI-only; native setters still recheck. No new dictation phase.
  Frontend action focus is a separate per-action intent guard: completion can
  restore only the initiating control (or its visible recovery target) in the
  same Settings visit, without intervening input/focus/navigation. Exclusion
  rows retain identity through metadata updates; successful removal selects
  next/previous Remove, then the picker. Failure retains the initiating Remove.

- Dashboard routing uses a revision-bound view context, not a recording lease.
  Focus loss, navigation, open menus/dialogs and shortcut capture revoke input
  eligibility. Native visibility/focus and recording guards remain authoritative.
  A physical hold keeps its receipt context through release/cancel; an ineligible
  dashboard press is absorbed, never converted into external dictation.
  `PracticeInputs` owns physical identity and early release, while `Practice`
  separately owns token/generation and finish-before-start acknowledgement.
  Existing external dictation retains its ordinary completion route. Own-app
  delivery refusal code 15 exits before clipboard fallback and usage publication.

- Product status observes explicit native readiness only and reuses explicit
  permission/download/device actions. Practice's input meter observes its existing
  recorder by token/generation/epoch; no Rust lock crosses synchronous native
  dispatch. Native focus, permission and cancellation checks and a post-dispatch
  lease check fail closed. Shortcut receipt is separate from button-start and
  transcription success; privacy teardown retires it with the meter and text.

- Recording controls persist an optional CoreAudio **UID**, never a device ID or
  name. Null follows system default at the next recording; an unavailable saved
  UID remains selected and fails closed. Listing is metadata-only. Capture resolves
  only the selected UID via CoreAudio translation and input-stream availability;
  default selection re-reads the current default each time. No names enumeration,
  cross-session/default/input cache or idle engine is needed. The configure
  FIFO saves a merged Store before publishing; no native setting/global default
  is changed. A frozen UID goes to the existing recorder, which binds its engine
   before format/converter creation, revalidates after engine startup,
  and fails the existing pipeline on route changes. Hardware acceptance is separate.
  Both capsule and practice timers observe the existing Session's accepted sample
   count and frozen limit, not wall time (hardware startup counts zero). Generation/epoch
   and practice-token checks bound observations; no second recorder is created.

- Capture hardware is owned by the admitted session's serial queue, not AppKit.
   One session establishes input only and accepts PCM immediately after validated
   readiness, without a start cue or quiet tail. Completion asset loading and
   optional output-only engine construction/prepare/start are deferred until
   accepted PCM is closed and drained. Freeze completion output UID metadata at
   admission; unavailable/changed output never prevents listening or falls back.
   Observe configuration changes before format/tap/prepare/start, latch
  changes across startup, and revalidate device and format before accepting PCM.
  Install the tap with that exact fresh hardware format, explicitly reconciling
  the input node's potentially stale output format. Hardware, node output and
  tap/converter input must agree before prepare, before start and after start;
  nil tap format can retain a stale cached output rate. Never write hardware
  sample rates or substitute a cached client format.
  Running with acceptance closed is not accepted capture. Post-start/preaccept
   input notifications advance a locked revision only; after input preparation
  and again before acceptance, the serial owner confirms frozen device identity,
  hardware/node/converter format and actual engine running state. The final
  revision/tombstone check and acceptance commit are atomic. No OS reads occur
   in notification callbacks, no new preparation/retry is granted by these
   post-start notifications, and runtime
   accepted-input notifications also advance the revision and request read-only
   certification on the existing owner after route-lock release. Actual selected/
   default device, frozen UID/AU binding, fresh hardware/node versus frozen tap/
   converter formats and actual running state must agree, regardless of first PCM
   or elapsed time. Exact-format PCM remains provisional; failed certification
   rejects all partial transcription. A notification during validation fails
   closed without retry. An independent 3 s pending-certification watchdog bounds
   blocked validation. Neither validation success nor cancellation/deadline can
   reopen a producer. Deferred output failures cannot poison certified drained PCM.
  Startup deadlines are lock-protected phase facts, not reason strings: the
   independent 3 s hardware budget covers factory/input preparation and
   validation through successful `route_ready`, which atomically retires
   it and arms a separate independent 3 s acceptance-handoff budget. Handoff covers
    immediate enable/revalidation until actual
  readiness, failure or cancellation. No completion extends that budget; stale
   hardware deadlines cannot kill handoff. Audible and muted sessions both enable
   immediately with no cue/tail delay. Both deadlines can revoke/report while
  the serial OS owner is blocked; cleanup/retirement still waits for that owner.
  First failure retains `hardware_startup_timeout` or `cue_handoff_timeout` unless
  an earlier cause already exists. Total logical startup is bounded by 3 + 3 s,
  not a global 3 s whole-startup deadline; end-cue timeout stays nonfatal.
  A narrow Objective-C `@try/@catch` adapter turns AVAudioEngine tap/prepare/start
  (and teardown) exceptions into errors on macOS 14, not a process abort. Swift
  `catch` alone cannot catch NSException. Failed/retired startup publishes no PCM;
  The session's existing generation/epoch sink owns the startup error. Initial
  observed configuration negotiation throughout initial startup (observer install
  through tap/prepare/start and the locked running-state commit) may reconcile at most once on the same
  input engine, before cues/accepted PCM, after healthy attempt teardown and
  original UID/epoch/start-gate checks. Cancellation is a permanent tombstone;
  generic exceptions (even alongside an observed change), teardown failure, UID changes and live recording failures
  never authorize another attempt. There is no UID fallback, permission change
   or new recording owner. Preparation is single-use, including after acceptance;
   successful second preparation alone publishes its numeric reconciliation
   certificate for both release gates. Partial installation
  closes the producer, attempts both engine stop and tap removal independently,
  and drains/discards before return. Runtime route failure still defeats partial
  transcription. Synthetic adapter tests exercise these production operations
  and real Objective-C throws without constructing an engine or opening hardware;
  macOS 14/Bluetooth installed-app acceptance is a separate gate.
   Normal Finish closes/drains accepted PCM, then performs fresh input validation
   and commits the live session drain fact and unchanged route revision atomically
   before EOS or deferred end-cue work. Notification tasks queued behind Finish
   cannot escape this final certificate; a missing validator fails closed. Actual
   route/format/running changes during converter drain fail final validation.
   Notifications during final reads or before certificate commit fail the revision
   check; after commit they may retire
   completion but not poison final PCM. Cleanup's early drained flag is not the
   successful certificate. Lock order is session -> preparation (revoke) -> route
   -> producer; callbacks release route/preparation before session access. No OS
   reads or converter waits occur under these locks. No PCM,
   cancellation and failed drain play no end cue. Completion output errors/timeouts
   are nonfatal; its independently armed deadline precedes deferred construction
   and prevents late playback. Blocked OS calls retain the real owner until cleanup.
   Native retirement is a separate
  barrier before Rust publishes idle or releases its slot. All synchronous owner
  waits happen outside AppKit. See [audio session ownership](AUDIO-SESSION.md).

- Practice owns stable bounded status/copy/action slots, including the native
  status header and Home diagnostic area. Contextual controls reuse grid
  positions; retiring focused controls transfers focus without scrolling. Real
  long errors scroll within their status slot instead of moving the card/activity.
  The normal header cancel is hidden while the Practice controller owns a live
  or retiring request, or the last global status snapshot describes a Practice
  capture. The Private editor keeps its own cancel path. This is
  presentation only and does not change native capture authorization.
  Fresh-document CDP assertions cover pending/recording/meter/timer/processing/
  complete/error/retry/cancel at 320/400/740/980px, including native status changes.
  Populated practice/general status regions are named keyboard tab stops with
  bounded scrolling and stable text nodes; empty reserved slots are not tab stops.
  Recovery uses existing microphone/settings/setup destinations, never inferred
  URLs or uncertain paste retries. Settings back and modal dismissal restore
  only currently eligible practice context, not held input. Group 4 is partial:
  production-DOM CDP key/AX evidence is not macOS VoiceOver acceptance.

- `src/state.ts`: separate dictation/practice/update phase spaces; readonly phase
  policies fail closed for unknown/disconnected states. There is deliberately no
  global `downloading` state: a model download and an app update are different owners.
- `tests/fixtures/action-policy.json`: common truth table exercised by Node's real
  frontend policies and Rust's actual configuration/preview/cancel/install guards.
  It freezes existing eligibility, including the stricter update refusal for
  `not_pasted`; it does not relax guards for uncommitted work.
- `tests/updates.test.mjs`: revision/stale-response, unknown/incomplete snapshot,
  plus a persistent footer projection of local updater status. Only a validated
  available offer receives the prominent update action; error/unknown/expired
  observations never imply up to date. Local status/progress IPC is coalesced,
  without authorizing network checks or installation. The inline offer click
  rechecks metadata before installing only that displayed version. Coverage includes
  revocable preparation, exact-version consent, duplicate invoke and monotonic
  progress behavior. Ordinary polling remains local. Native status invalidates idle offers at exactly ten
  minutes; errors clear offer/version/notes, never the installed version. Expired
  confirmation refreshes within the owning RAII operation before the idle lease
  or any archive bytes; changed versions return a fresh offer requiring review.
  The frontend separately observes an active `install_update` invoke: native
  validation still displays `checking`, but must already revoke Home Practice
  context/text/meter. Ordinary feed checks do not revoke it. This local intent
  retires only with its invoke and re-renders eligibility; it grants no native
  authority or automatic recording on retirement.
- `tests/state-catalog.test.mjs`: unique IDs, resolvable owners/anchors/test paths
  and valid dependency references. Catalog cycles reflect coordination, not a
  scheduling order; do not topologically reorder runtime code from this graph.
- `allowImportingTsExtensions` supports direct `.ts` imports in Node 24's existing
  type-stripped test path and the existing no-emit/Vite build. No new runtime/test
  dependency or generated code is introduced.

```sh
node --test tests/state.test.mjs tests/state-catalog.test.mjs tests/updates.test.mjs
cargo test --manifest-path src-tauri/Cargo.toml --locked phase_policy_matches_shared_frontend_contract
npm test
npm run build
```

## Change protocol and next priorities

Before adding a phase/flag, find its owner here and specify the event, stale-work
identity, rejected transitions, side effects and error recovery. Update the
catalog and shared policy tests in the same change. Keep OS-sensitive authority
where it lives; do not hold Rust state locks across synchronous native dispatch.

Do not replace every boolean with an enum at once. Next extractions should be
complete, independently tested work units: shortcut capture (UI promise/deadline
ownership), then preference pending/editing coordination. Native delivery, audio
teardown and the recording FIFO have the highest safety impact and should only
change for a demonstrated issue with adapter-level regressions and real acceptance.

No wire format, native ABI, settings schema, model, usage, signing key or Windows
support scope changes are part of this state-contract work. Beta 9 remains the
separately signed repair distribution; these source changes do not silently replace
its immutable app or establish future OTA/dictation acceptance.
