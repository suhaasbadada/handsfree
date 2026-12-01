#!/usr/bin/env python3
# Offline experiment only: no microphone, application control or delivery.
"""Stream a local 16 kHz mono WAV through the HandsFree keyword candidates."""

import argparse
import array
import json
import re
import sys
import tempfile
import wave
from pathlib import Path

RATE = 16_000
FRAME = 1_280
KEYWORDS = {"wake": "▁HE Y ▁F RE E", "finish": "▁S END ▁IT"}


def is_standalone_finish(text):
    # Do not trim arbitrary words, punctuation between tokens, or suffixes.
    return re.fullmatch(r"send\s+it[.!?]?", text.strip(), re.IGNORECASE) is not None


def frames(samples):
    pcm = array.array("h")
    pcm.frombytes(samples)
    if sys.byteorder != "little":
        pcm.byteswap()
    return [sample / 32768.0 for sample in pcm]


def probe(path, spotter):
    with wave.open(str(path), "rb") as audio:
        if (audio.getframerate(), audio.getnchannels(), audio.getsampwidth()) != (RATE, 1, 2):
            raise ValueError("Use a mono 16 kHz, signed 16-bit PCM WAV")
        stream = spotter.create_stream()
        consumed = 0

        def decode(samples):
            stream.accept_waveform(RATE, samples)
            while spotter.is_ready(stream):
                spotter.decode_stream(stream)
                if spotter.get_result(stream) == "handsfree_probe":
                    return True
            return False

        while data := audio.readframes(FRAME):
            samples = frames(data)
            consumed += len(samples)
            if decode(samples):
                return consumed / RATE, False
        # The decoder needs lookahead at the end of a file. This is not real audio.
        if decode([0.0] * (RATE // 2)):
            return consumed / RATE, True
    return None, False


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("model", type=Path, help="Extracted English GigaSpeech Zipformer KWS model")
    parser.add_argument("phrase", choices=KEYWORDS)
    parser.add_argument("wav", type=Path, nargs="+")
    parser.add_argument("--verify-finish", type=Path, metavar="WHISPER_MODEL",
                        help="Verify a finish candidate against a local model; each WAV must be one pause-delimited utterance")
    args = parser.parse_args()
    if args.verify_finish is not None and (args.phrase != "finish" or not args.verify_finish.is_file()):
        parser.error("--verify-finish requires finish mode and an existing local Whisper model")

    from sherpa_onnx import KeywordSpotter

    verifier = None
    if args.verify_finish is not None:
        from pywhispercpp.model import Model

        verifier = Model(str(args.verify_finish.resolve()), language="en", translate=False,
                         print_realtime=False, print_progress=False, print_timestamps=False,
                         redirect_whispercpp_logs_to=sys.stderr)

    stem = "epoch-12-avg-2-chunk-16-left-64.int8.onnx"
    with tempfile.TemporaryDirectory(prefix="handsfree-keywords-") as temporary:
        keywords = Path(temporary) / "keywords.txt"
        keywords.write_text(f"{KEYWORDS[args.phrase]} @handsfree_probe\n", encoding="utf-8")
        spotter = KeywordSpotter(
            tokens=str(args.model / "tokens.txt"),
            encoder=str(args.model / f"encoder-{stem}"),
            decoder=str(args.model / f"decoder-{stem}"),
            joiner=str(args.model / f"joiner-{stem}"),
            keywords_file=str(keywords),
            num_threads=1,
        )
        for index, path in enumerate(args.wav):
            at, padded = probe(path, spotter)
            result = {"clip": index, "phrase": args.phrase, "detected": at is not None,
                      "input_seconds_at_detection": at, "used_end_padding": padded}
            if verifier is not None:
                # Pass decoded samples rather than a path (no external decoder).
                import numpy as np

                accepted = False
                if at is not None:
                    with wave.open(str(path), "rb") as audio:
                        # A long clip cannot be a standalone two-word command.
                        if audio.getnframes() <= 4 * RATE:
                            samples = np.asarray(frames(audio.readframes(4 * RATE)), dtype=np.float32)
                            segments = verifier.transcribe(samples, no_context=True)
                            accepted = is_standalone_finish(" ".join(segment.text for segment in segments))
                result["standalone_finish"] = accepted
            print(json.dumps(result))


if __name__ == "__main__":
    main()
