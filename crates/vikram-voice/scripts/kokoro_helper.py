#!/usr/bin/env python3
"""Persistent Kokoro-82M local TTS helper for vikram-voice.

Protocol: one JSON object per line on stdin/stdout.
  startup: {"type": "ready", "module": "kokoro_onnx"|"kokoro"}
  request: {"type": "synthesize", "text": ..., "voice": "af_heart", "speed": 1.0}
  reply:   {"type": "result", "ok": true, "wav_b64": ..., "sample_rate": 24000, "voice": ...}
           {"type": "result", "ok": false, "error": ...}
  ping / shutdown share the helper protocol.

`--check` prints one JSON readiness object and exits 0 (ready) or 1 (missing).
Supports `kokoro-onnx` first (Kokoro class, ONNX runtime) and then the `kokoro`
package (KPipeline, PyTorch). Model files can be passed with --model/--voices;
without them kokoro-onnx files are downloaded once into $VIKRAM_HOME/kokoro
(or ~/.vikram/kokoro).
"""
import argparse
import base64
import io
import json
import os
import sys
import urllib.request
import wave
from pathlib import Path

DEFAULT_MODEL_URL = (
    "https://github.com/thewh1teagle/kokoro-onnx/releases/download/model-files-v1.0/kokoro-v1.0.onnx"
)
DEFAULT_VOICES_URL = (
    "https://github.com/thewh1teagle/kokoro-onnx/releases/download/model-files-v1.0/voices-v1.0.bin"
)
MODEL_FILENAME = "kokoro-v1.0.onnx"
VOICES_FILENAME = "voices-v1.0.bin"
LANG_CODES = {"a", "b", "z", "j", "f", "i", "p", "h", "e"}


def emit(obj):
    sys.stdout.write(json.dumps(obj, separators=(",", ":")) + "\n")
    sys.stdout.flush()


def detect_module():
    try:
        import kokoro_onnx  # noqa: F401
        return "kokoro_onnx"
    except Exception:
        pass
    try:
        import kokoro  # noqa: F401
        return "kokoro"
    except Exception:
        return None


def check_readiness():
    module = detect_module()
    if module:
        version = "unknown"
        try:
            pkg = __import__(module)
            version = getattr(pkg, "__version__", "unknown")
        except Exception:
            pass
        emit({"ok": True, "module": module, "version": version})
        return 0
    emit({
        "ok": False,
        "error": "Kokoro is not installed (need `pip install kokoro-onnx` or `pip install kokoro`)",
    })
    return 1


def cache_dir():
    home = os.environ.get("VIKRAM_HOME")
    root = Path(home) if home else Path.home() / ".vikram"
    path = root / "kokoro"
    path.mkdir(parents=True, exist_ok=True)
    return path


def ensure_file(path, url, filename):
    if path and Path(path).is_file():
        return str(path)
    target = cache_dir() / filename
    if target.is_file() and target.stat().st_size > 0:
        return str(target)
    print(f"kokoro: downloading {filename} (one time)", file=sys.stderr)
    tmp = target.with_suffix(target.suffix + ".part")
    with urllib.request.urlopen(url, timeout=120) as response, open(tmp, "wb") as out:
        while True:
            block = response.read(1024 * 1024)
            if not block:
                break
            out.write(block)
    tmp.replace(target)
    return str(target)


def lang_for_voice(voice):
    prefix = (voice or "a")[:1].lower()
    return prefix if prefix in LANG_CODES else "a"


class Synthesizer:
    def __init__(self, args):
        self.args = args
        self.module = detect_module()
        self.kokoro = None
        self.pipelines = {}
        self.sample_rate = 24000

    def _load_onnx(self):
        from kokoro_onnx import Kokoro
        model = ensure_file(self.args.model, DEFAULT_MODEL_URL, MODEL_FILENAME) if not self.args.model else self.args.model
        voices = ensure_file(self.args.voices, DEFAULT_VOICES_URL, VOICES_FILENAME) if not self.args.voices else self.args.voices
        if not Path(model).is_file():
            raise RuntimeError(f"kokoro model file not found: {model}")
        if not Path(voices).is_file():
            raise RuntimeError(f"kokoro voices file not found: {voices}")
        self.kokoro = Kokoro(model, voices)

    def _pipeline(self, lang_code):
        if lang_code in self.pipelines:
            return self.pipelines[lang_code]
        try:
            import kokoro
            pipeline = kokoro.KPipeline(lang_code=lang_code, repo_id="hexgrad/Kokoro-82M")
        except SystemExit as exc:
            raise RuntimeError(
                "Kokoro failed during spaCy setup; try installing en_core_web_sm"
            ) from exc
        self.pipelines[lang_code] = pipeline
        return pipeline

    def synthesize(self, text, voice, speed):
        import numpy as np
        if self.module == "kokoro_onnx":
            if self.kokoro is None:
                self._load_onnx()
            result = self.kokoro.create(text, voice=voice, speed=speed, lang="en-us")
            if isinstance(result, tuple) and len(result) >= 2:
                samples, sample_rate = result[0], int(result[1])
            else:
                samples, sample_rate = result, 24000
            audio = np.asarray(samples, dtype=np.float32).reshape(-1)
        else:
            pipeline = self._pipeline(lang_for_voice(voice))
            chunks = []
            for _gs, _ps, chunk in pipeline(text, voice=voice, speed=speed):
                chunks.append(np.asarray(chunk, dtype=np.float32).reshape(-1))
            if not chunks:
                raise RuntimeError("Kokoro produced no audio")
            audio = np.concatenate(chunks)
            sample_rate = 24000
        clipped = np.clip(audio, -1.0, 1.0)
        pcm = (clipped * 32767.0).astype("<i2")
        buffer = io.BytesIO()
        with wave.open(buffer, "wb") as wav:
            wav.setnchannels(1)
            wav.setsampwidth(2)
            wav.setframerate(sample_rate)
            wav.writeframes(pcm.tobytes())
        return buffer.getvalue(), sample_rate


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--check", action="store_true")
    parser.add_argument("--model", default="")
    parser.add_argument("--voices", default="")
    args = parser.parse_args()

    if args.check:
        return check_readiness()

    module = detect_module()
    if not module:
        emit({"type": "error", "error": "Kokoro is not installed (need kokoro-onnx or kokoro)"})
        return 1
    synth = Synthesizer(args)
    emit({"type": "ready", "module": module})

    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            request = json.loads(line)
        except Exception as exc:
            emit({"type": "result", "ok": False, "error": f"bad json: {exc}"})
            continue
        kind = request.get("type", "synthesize")
        if kind == "ping":
            emit({"type": "pong", "ok": True, "module": synth.module})
            continue
        if kind == "shutdown":
            emit({"type": "result", "ok": True})
            return 0
        if kind != "synthesize":
            emit({"type": "result", "ok": False, "error": f"unknown request type {kind!r}"})
            continue
        text = (request.get("text") or "").strip()
        if not text:
            emit({"type": "result", "ok": False, "error": "empty text"})
            continue
        voice = (request.get("voice") or "af_heart").strip() or "af_heart"
        speed = float(request.get("speed") or 1.0)
        try:
            wav, sample_rate = synth.synthesize(text, voice, speed)
            emit({
                "type": "result",
                "ok": True,
                "wav_b64": base64.b64encode(wav).decode("ascii"),
                "sample_rate": sample_rate,
                "voice": voice,
            })
        except Exception as exc:
            emit({"type": "result", "ok": False, "error": str(exc)})
    return 0


if __name__ == "__main__":
    sys.exit(main())
