# “HandsFree start” voice activation

The Mac implementation is off by default. Enable **Settings → Dictation →
Voice activation**, grant Speech Recognition access, and select **System default**
for the microphone. Focus a supported text field in another app, say **HandsFree start**,
and wait for the recording capsule to show that capture is ready. Dictate, pause,
then say **Send it** by itself. It finishes transcription and pastes into the
original field; it never clicks Send or presses Enter. With Voice activation
enabled, **Send it** also works after a keyboard or Practice start. Practice
still only shows text in the private editor. Escape cancels. Use the capsule's
finish control if the spoken command is missed.

The app requires Apple's on-device English speech recognizer for the wake phrase
and never falls back to server recognition. Pause shortcuts also pauses the idle
listener. Turning off Voice activation or quitting HandsFree also stops background
listening. The wake phrase is not part of the recording, and no wake audio or
transcript is written to disk. Voice-started dictation requires a verifiable field:
it never uses Compatibility paste or leaves a fallback copy on the clipboard.

## Offline research probe

The earlier offline probe uses sherpa-onnx's
existing English keyword-spotting model with that model's tokenizations of
**Hey Free** and **Send it**. No phrase-specific training is required for this
experiment. Neither the Python runtime nor model is bundled with HandsFree.

Run the probe on local mono 16 kHz signed 16-bit PCM WAVs using the extracted
[English GigaSpeech keyword model](https://github.com/k2-fsa/sherpa-onnx/releases/download/kws-models/sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01.tar.bz2):

```sh
uv run --no-project --with sherpa-onnx==1.13.0 scripts/probe-wake-words.py "$KWS_DIR" wake positive.wav negative.wav
uv run --no-project --with sherpa-onnx==1.13.0 --with pywhispercpp==1.4.1 \
  scripts/probe-wake-words.py "$KWS_DIR" finish standalone.wav in-a-sentence.wav \
  --verify-finish "$LOCAL_WHISPER_MODEL"
```

The verifier expects each WAV to be a single pause-delimited utterance; this
probe does not perform live endpoint detection. The probe reports detections and
the amount of input fed when detected, not a measured microphone-to-action
latency. It never opens the microphone, starts a dictation, pastes, or prints
the verifier's transcript. Keep recordings and model files out of Git.

## First offline smoke result

The three quantized spotter files total about 5 MB on disk, excluding the
runtime. Four synthetic macOS voices triggered “Hey Free”; the two controls
“Hey, three” and “Feel free to call” did not. The raw spotter detected
“Send it” both in isolation and in “I will send it tomorrow.” The existing
English Whisper model, used as a whole-utterance check, accepted the former
and rejected the latter. “Spend it” did not trigger. This is a smoke test,
not a false-activation rate, native runtime measurement, or live acceptance.

## Before release

Run the live flow on the exact signed candidate, including permission denial,
no-network operation, microphone ownership handoff, pause and cancellation,
inline “send it” and focus changes. Test with real voices, nearby conversation,
and media playback. The offline sherpa experiment does not establish quality
for Apple's recognizer or for the live microphone handoff.
