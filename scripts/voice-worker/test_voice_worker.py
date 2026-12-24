#!/usr/bin/env python3
"""Unit and end-to-end tests for SwarmHub's local HTTP voice transcription worker."""

from __future__ import annotations

import array
import json
import os
import sys
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.request
import wave
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import voice_worker as vw  # noqa: E402


class VoiceWorkerTests(unittest.TestCase):
    def test_bind_host_allows_only_loopback_and_tailscale(self) -> None:
        for ok in ("127.0.0.1", "::1", "localhost", "100.64.0.1", "100.64.0.10", "100.127.255.254"):
            self.assertTrue(vw.is_allowed_bind_host(ok), f"expected allowed: {ok}")
        for bad in ("0.0.0.0", "::", "8.8.8.8", "192.168.1.50", "10.0.0.5", "example.com"):
            self.assertFalse(vw.is_allowed_bind_host(bad), f"expected rejected: {bad}")

    def test_token_file_requires_0600_permissions(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tok_path = Path(tmp) / "voice.token"
            tok_path.write_text("0123456789abcdef0123456789abcdef\n", encoding="utf-8")

            os.chmod(tok_path, 0o644)
            with self.assertRaises(PermissionError):
                vw.load_token_from_0600_file(tok_path)

            os.chmod(tok_path, 0o600)
            self.assertEqual(vw.load_token_from_0600_file(tok_path), "0123456789abcdef0123456789abcdef")

    def test_end_to_end_temp_port_auth_limits_cleanup_and_no_text_in_logs(self) -> None:
        secret_text = "Tajny tekst transkrypcji 987654"
        seen_paths: list[Path] = []
        logs: list[str] = []

        def fake_transcribe(wav_path: Path, language: str, timeout: float):
            seen_paths.append(wav_path)
            self.assertTrue(wav_path.is_file())
            payload = wav_path.read_bytes()
            if payload == b"slow-audio":
                raise TimeoutError("slow")
            if payload == b"block-audio":
                time.sleep(0.35)
            return secret_text, ("pl" if language == "auto" else language)

        with tempfile.TemporaryDirectory() as tmp:
            tok_path = Path(tmp) / "token"
            tok_path.write_text("made-up-test-token-for-voice-worker", encoding="utf-8")
            os.chmod(tok_path, 0o600)
            token = vw.load_token_from_0600_file(tok_path)

            cfg = vw.WorkerConfig(
                host="127.0.0.1",
                port=0,
                token=token,
                max_bytes=128,
                timeout_secs=2.0,
                concurrency=1,
                transcribe_fn=fake_transcribe,
                skip_ffmpeg=True,
                log_fn=logs.append,
            )
            server = vw.create_server(cfg)
            port = server.server_address[1]
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                base = f"http://127.0.0.1:{port}"

                # 1. Health endpoint
                with urllib.request.urlopen(f"{base}/health", timeout=2) as resp:
                    self.assertEqual(resp.status, 200)
                    self.assertEqual(json.loads(resp.read()), {"status": "ok"})

                # 2. Missing/wrong token rejected with 401
                req_no_auth = urllib.request.Request(f"{base}/transcribe", data=b"audio", method="POST")
                with self.assertRaises(urllib.error.HTTPError) as ctx:
                    urllib.request.urlopen(req_no_auth, timeout=2)
                self.assertEqual(ctx.exception.code, 401)
                ctx.exception.close()

                # 3. Payload over max_bytes rejected with 413
                req_big = urllib.request.Request(
                    f"{base}/transcribe",
                    data=b"x" * 200,
                    method="POST",
                    headers={"Authorization": f"Bearer {token}"},
                )
                with self.assertRaises(urllib.error.HTTPError) as ctx:
                    urllib.request.urlopen(req_big, timeout=2)
                self.assertEqual(ctx.exception.code, 413)
                ctx.exception.close()

                # 4. Timeout returns 504
                req_slow = urllib.request.Request(
                    f"{base}/transcribe",
                    data=b"slow-audio",
                    method="POST",
                    headers={"Authorization": f"Bearer {token}"},
                )
                with self.assertRaises(urllib.error.HTTPError) as ctx:
                    urllib.request.urlopen(req_slow, timeout=2)
                self.assertEqual(ctx.exception.code, 504)
                ctx.exception.close()

                # 5. Valid transcription returns expected JSON contract
                req_ok = urllib.request.Request(
                    f"{base}/transcribe",
                    data=b"valid-audio-bytes",
                    method="POST",
                    headers={
                        "Authorization": f"Bearer {token}",
                        "X-Voice-Language": "auto",
                        "X-Voice-Ext": "m4a",
                    },
                )
                with urllib.request.urlopen(req_ok, timeout=2) as resp:
                    self.assertEqual(resp.status, 200)
                    parsed = json.loads(resp.read())
                self.assertEqual(parsed["text"], secret_text)
                self.assertEqual(parsed["language"], "pl")
                self.assertIn("duration_ms", parsed)

                # 6. All temporary audio files and parent temp dirs were deleted
                self.assertGreaterEqual(len(seen_paths), 2)
                for p in seen_paths:
                    self.assertFalse(p.exists(), f"temp file leaked: {p}")
                    self.assertFalse(p.parent.exists(), f"temp dir leaked: {p.parent}")

                # 7. Logs never contain transcript text or secret token
                joined_logs = "\n".join(logs)
                self.assertNotIn(secret_text, joined_logs)
                self.assertNotIn(token, joined_logs)
                self.assertIn("POST /transcribe status=200", joined_logs)
            finally:
                server.shutdown()
                server.server_close()
                thread.join(timeout=2)


class SplitTests(unittest.TestCase):
    def write(self, path, samples, rate=16000):
        with wave.open(str(path), "wb") as w:
            w.setnchannels(1); w.setsampwidth(2); w.setframerate(rate); w.writeframes(samples.tobytes())

    def read(self, path):
        with wave.open(str(path), "rb") as r:
            out = array.array("h"); out.frombytes(r.readframes(r.getnframes())); return out

    def test_long_audio_is_cut_in_pauses_and_nothing_is_lost(self):
        rate = 16000
        with tempfile.TemporaryDirectory() as tmp:
            samples = array.array("h", [3000 if (i // 40) % 2 else -3000 for i in range(rate * 70)])
            for second in (20, 44):  # half a second of silence
                samples[second * rate : second * rate + rate // 2] = array.array("h", [0] * (rate // 2))
            src = Path(tmp) / "converted.wav"
            self.write(src, samples)
            pieces = [self.read(p) for p in vw.split_wav_at_pauses(src)]
            self.assertEqual(sum(pieces, array.array("h")), samples)
            self.assertTrue(all(len(p) <= 28 * rate for p in pieces))
            self.assertTrue(20 <= len(pieces[0]) / rate <= 20.5)
            self.assertTrue(44 <= (len(pieces[0]) + len(pieces[1])) / rate <= 44.5)

    def test_short_audio_is_left_whole(self):
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "converted.wav"
            self.write(src, array.array("h", [100] * 16000 * 5))
            self.assertEqual(vw.split_wav_at_pauses(src), [src])


if __name__ == "__main__":
    unittest.main()
