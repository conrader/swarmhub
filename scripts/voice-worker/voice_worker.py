#!/usr/bin/env python3
"""SwarmHub local HTTP voice transcription worker.

Speaks the `LocalHttp` contract expected by `HerdrWorkspace/src/voice.rs`:
  POST /transcribe
    Headers:
      Authorization: Bearer <token>
      X-Voice-Language: auto | pl | en | ...
      X-Voice-Ext: m4a | wav | ...
    Body: raw audio bytes (up to --max-bytes, default 10 MiB)
    200 JSON: {"text": "...", "language": "pl" | null, "duration_ms": 3500}
  GET /health
    200 JSON: {"status": "ok"}

Security & privacy:
- Binds ONLY to loopback (127.0.0.1 / ::1) or Tailscale CGNAT (100.64.0.0/10).
- Requires a Bearer token read from a 0600 file (--token-file).
- Enforces payload size, audio duration, concurrency, and wall-clock timeout limits.
- Keeps whisper.cpp (`whisper-server`) loaded in memory on a private loopback port.
- Deletes all temporary audio immediately via TemporaryDirectory.
- Never logs audio bytes, filenames, or transcript text.
"""

from __future__ import annotations

import argparse
import array
import hmac
import http.client
import ipaddress
import json
import os
import re
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
import uuid
import wave
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Callable, Optional, Tuple

DEFAULT_MAX_BYTES = 10 * 1024 * 1024
DEFAULT_MAX_DURATION_SECS = 310.0  # 300 s app limit + 10 s tolerance
DEFAULT_TIMEOUT_SECS = 140.0  # a 5-minute recording takes about 50 s on a busy Mac mini
DEFAULT_CONCURRENCY = 2
ALLOWED_EXTS = frozenset({"m4a", "mp4", "wav", "ogg", "opus", "mp3", "flac", "webm", "caf", "aac"})
TAILSCALE_CGNAT = ipaddress.ip_network("100.64.0.0/10")
LANG_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9_-]{0,15}$")


def is_allowed_bind_host(host: str) -> bool:
    """Allow only loopback or Tailscale CGNAT (100.64.0.0/10) bind addresses."""
    clean = host.strip().strip("[]")
    if clean.lower() == "localhost":
        return True
    try:
        ip = ipaddress.ip_address(clean)
    except ValueError:
        return False
    if ip.is_loopback:
        return True
    if isinstance(ip, ipaddress.IPv4Address) and ip in TAILSCALE_CGNAT:
        return True
    return False


def load_token_from_0600_file(path: Path) -> str:
    """Read a non-empty secret token from a file restricted to owner read/write (0600)."""
    st = path.stat()
    if not stat.S_ISREG(st.st_mode):
        raise ValueError("Token path must be a regular file.")
    perms = stat.S_IMODE(st.st_mode)
    if perms & 0o077:
        raise PermissionError(
            f"Token file permissions are {oct(perms)}; must not be group/world accessible (use chmod 600)."
        )
    token = path.read_text(encoding="utf-8").strip()
    if len(token) < 16:
        raise ValueError("Token file is empty or shorter than 16 characters.")
    return token


def sanitize_language(raw: Optional[str]) -> str:
    if not raw:
        return "auto"
    cleaned = raw.strip()
    if not cleaned or not LANG_RE.match(cleaned):
        return "auto"
    return cleaned.lower()


def sanitize_ext(raw: Optional[str]) -> str:
    if not raw:
        return "m4a"
    cleaned = raw.strip().lower().lstrip(".")
    return cleaned if cleaned in ALLOWED_EXTS else "m4a"


def clean_transcript(text: str) -> str:
    parts = []
    for raw in text.splitlines():
        line = raw.strip()
        if not line:
            continue
        if (line.startswith("[") and line.endswith("]") and "]" not in line[1:-1]) or (
            line.startswith("(") and line.endswith(")") and ")" not in line[1:-1]
        ):
            continue
        parts.append(line)
    return " ".join(" ".join(parts).split())


def pick_free_loopback_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def probe_duration_secs(ffprobe_bin: str, audio_path: Path, timeout: float) -> Optional[float]:
    if not ffprobe_bin:
        return None
    try:
        proc = subprocess.run(
            [
                ffprobe_bin,
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-of",
                "default=noprint_wrappers=1:nokey=1",
                str(audio_path),
            ],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            timeout=min(timeout, 10.0),
            check=False,
        )
    except subprocess.TimeoutExpired:
        raise TimeoutError("Audio duration probe timed out.")
    except OSError:
        return None
    if proc.returncode != 0:
        return None
    try:
        val = float(proc.stdout.decode("utf-8", errors="ignore").strip())
        if val >= 0.0 and val == val and val != float("inf"):
            return val
    except ValueError:
        pass
    return None


def convert_to_wav(ffmpeg_bin: str, src: Path, dst: Path, timeout: float) -> None:
    try:
        proc = subprocess.run(
            [
                ffmpeg_bin,
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-i",
                str(src),
                "-ar",
                "16000",
                "-ac",
                "1",
                "-c:a",
                "pcm_s16le",
                str(dst),
            ],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=timeout,
            check=False,
        )
    except subprocess.TimeoutExpired:
        raise TimeoutError("Audio conversion timed out.")
    if proc.returncode != 0 or not dst.is_file() or dst.stat().st_size == 0:
        raise ValueError("Uploaded audio could not be decoded.")


def split_wav_at_pauses(src: Path, max_secs: float = 28.0, min_secs: float = 20.0) -> list[Path]:
    """Split 16-bit mono WAV into pieces of at most `max_secs`, each cut at the quietest moment.

    Whisper reads 30 s at a time and drops whole sentences from longer recordings, so every piece fits one window.
    Nothing is left out: the pieces joined together are exactly the original samples.
    """
    with wave.open(str(src), "rb") as reader:
        if reader.getnchannels() != 1 or reader.getsampwidth() != 2:
            raise ValueError("Converted audio is not 16-bit mono.")
        rate = reader.getframerate()
        samples = array.array("h")
        samples.frombytes(reader.readframes(reader.getnframes()))
    if sys.byteorder == "big":
        samples.byteswap()
    if len(samples) <= int(max_secs * rate):
        return [src]

    step = max(1, rate // 50)  # 20 ms
    level = [sum(map(abs, samples[i : i + step])) for i in range(0, len(samples), step)]
    around = 10  # 200 ms on each side
    pieces = []
    start = 0
    while len(samples) - start > int(max_secs * rate):
        first = (start + int(min_secs * rate)) // step
        last = (start + int(max_secs * rate)) // step
        cut = min(range(first, last), key=lambda i: sum(level[max(0, i - around) : i + around + 1])) * step
        pieces.append((start, cut))
        start = cut
    pieces.append((start, len(samples)))

    paths = []
    for index, (begin, end) in enumerate(pieces):
        path = src.with_name(f"{src.stem}-{index:03d}.wav")
        part = samples[begin:end]
        if sys.byteorder == "big":
            part.byteswap()
        with wave.open(str(path), "wb") as writer:
            writer.setnchannels(1)
            writer.setsampwidth(2)
            writer.setframerate(rate)
            writer.writeframes(part.tobytes())
        paths.append(path)
    return paths


class WhisperServerBackend:
    """Keeps whisper-server loaded warm in memory on a private loopback port."""

    def __init__(
        self,
        whisper_server_bin: str,
        model_path: str,
        ffmpeg_bin: str,
        ffprobe_bin: str,
        threads: int = 4,
    ) -> None:
        self.whisper_server_bin = whisper_server_bin
        self.model_path = model_path
        self.ffmpeg_bin = ffmpeg_bin
        self.ffprobe_bin = ffprobe_bin
        self.threads = max(1, threads)
        self._lock = threading.Lock()
        self._proc: Optional[subprocess.Popen[bytes]] = None
        self._port: Optional[int] = None

    def start(self, ready_timeout: float = 60.0) -> None:
        with self._lock:
            self._ensure_running_locked(ready_timeout=ready_timeout)

    def stop(self) -> None:
        with self._lock:
            proc = self._proc
            self._proc = None
            self._port = None
        if proc is not None:
            try:
                proc.terminate()
                proc.wait(timeout=5.0)
            except Exception:
                try:
                    proc.kill()
                except Exception:
                    pass

    def _ensure_running_locked(self, ready_timeout: float = 60.0) -> int:
        if self._proc is not None and self._proc.poll() is None and self._port is not None:
            return self._port
        if not os.path.isfile(self.model_path):
            raise RuntimeError(f"Model file not found: {self.model_path}")
        port = pick_free_loopback_port()
        cmd = [
            self.whisper_server_bin,
            "-m",
            self.model_path,
            "-t",
            str(self.threads),
            "-l",
            "auto",
            "-nt",
            "-sns",
            "--host",
            "127.0.0.1",
            "--port",
            str(port),
        ]
        proc = subprocess.Popen(
            cmd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        deadline = time.monotonic() + ready_timeout
        health_url = f"http://127.0.0.1:{port}/health"
        while time.monotonic() < deadline:
            if proc.poll() is not None:
                raise RuntimeError(f"whisper-server exited early with status {proc.returncode}.")
            try:
                with urllib.request.urlopen(health_url, timeout=1.0) as resp:
                    if resp.status == 200:
                        self._proc = proc
                        self._port = port
                        return port
            except Exception:
                time.sleep(0.15)
        try:
            proc.terminate()
        except Exception:
            pass
        raise TimeoutError("Timed out waiting for whisper-server to load model.")

    def transcribe_wav(self, wav_path: Path, language: str, timeout: float) -> Tuple[str, Optional[str]]:
        deadline = time.monotonic() + timeout
        texts = []
        det_lang: Optional[str] = None
        for piece in split_wav_at_pauses(wav_path):
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError("Transcription timed out.")
            text, piece_lang = self._transcribe_piece(piece, language, remaining)
            if text:
                texts.append(text)
                det_lang = det_lang or piece_lang
        return " ".join(texts), det_lang

    def _transcribe_piece(self, wav_path: Path, language: str, timeout: float) -> Tuple[str, Optional[str]]:
        with self._lock:
            port = self._ensure_running_locked(ready_timeout=min(timeout, 30.0))

        boundary = f"SwarmHubWorker-{uuid.uuid4().hex}"
        wav_bytes = wav_path.read_bytes()
        parts = []
        fields = [
            ("response_format", "verbose_json"),
            ("temperature", "0.0"),
            ("language", language),
        ]
        for name, value in fields:
            parts.append(
                f"--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n".encode("utf-8")
            )
        parts.append(
            f"--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\n"
            f"Content-Type: audio/wav\r\n\r\n".encode("utf-8")
        )
        parts.append(wav_bytes)
        parts.append(f"\r\n--{boundary}--\r\n".encode("utf-8"))
        body = b"".join(parts)

        req = urllib.request.Request(
            f"http://127.0.0.1:{port}/inference",
            data=body,
            method="POST",
            headers={"Content-Type": f"multipart/form-data; boundary={boundary}"},
        )
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                raw = resp.read().decode("utf-8", errors="replace")
        except (TimeoutError, socket.timeout):
            raise TimeoutError("Transcription timed out.")
        except urllib.error.URLError as exc:
            if isinstance(exc.reason, (TimeoutError, socket.timeout)):
                raise TimeoutError("Transcription timed out.")
            raise RuntimeError("Local whisper-server request failed.")

        data = json.loads(raw)
        text = clean_transcript(str(data.get("text", "")))
        det_lang = data.get("language")
        if isinstance(det_lang, str):
            sanitized = sanitize_language(det_lang)
            det_lang = None if sanitized == "auto" else sanitized
        else:
            det_lang = None if language == "auto" else language
        return text, det_lang


class WorkerConfig:
    def __init__(
        self,
        *,
        host: str,
        port: int,
        token: str,
        max_bytes: int = DEFAULT_MAX_BYTES,
        max_duration_secs: float = DEFAULT_MAX_DURATION_SECS,
        timeout_secs: float = DEFAULT_TIMEOUT_SECS,
        concurrency: int = DEFAULT_CONCURRENCY,
        ffmpeg_bin: str = "/opt/homebrew/bin/ffmpeg",
        ffprobe_bin: str = "/opt/homebrew/bin/ffprobe",
        transcribe_fn: Optional[Callable[[Path, str, float], Tuple[str, Optional[str]]]] = None,
        skip_ffmpeg: bool = False,
        log_fn: Optional[Callable[[str], None]] = None,
    ) -> None:
        if not is_allowed_bind_host(host):
            raise ValueError(
                f"Refusing to bind to '{host}'. Only loopback (127.0.0.1/::1) or Tailscale (100.64.0.0/10) is allowed."
            )
        self.host = host
        self.port = port
        self.token = token
        self.max_bytes = max_bytes
        self.max_duration_secs = max_duration_secs
        self.timeout_secs = timeout_secs
        self.semaphore = threading.BoundedSemaphore(max(1, concurrency))
        self.ffmpeg_bin = ffmpeg_bin
        self.ffprobe_bin = ffprobe_bin
        self.transcribe_fn = transcribe_fn
        self.skip_ffmpeg = skip_ffmpeg
        self.log_fn = log_fn or (lambda line: sys.stderr.write(line + "\n"))


def make_handler(config: WorkerConfig):
    class VoiceWorkerHandler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, fmt: str, *args) -> None:
            # Suppress default BaseHTTPRequestHandler logging; emit safe metadata-only lines instead.
            return

        def _send_json(self, status: int, payload: dict) -> None:
            body = json.dumps(payload, ensure_ascii=False).encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(body)

        def _check_auth(self) -> bool:
            header = self.headers.get("Authorization", "")
            if not header.startswith("Bearer "):
                return False
            supplied = header[7:].strip()
            return hmac.compare_digest(supplied, config.token)

        def do_GET(self) -> None:
            if self.path == "/health":
                self._send_json(200, {"status": "ok"})
            else:
                self._send_json(404, {"error": "not found"})

        def do_POST(self) -> None:
            started = time.monotonic()
            if self.path != "/transcribe":
                self._send_json(404, {"error": "not found"})
                return
            if not self._check_auth():
                self._send_json(401, {"error": "unauthorized"})
                self._audit(401, 0, started)
                return

            content_length_raw = self.headers.get("Content-Length")
            if content_length_raw is None:
                self._send_json(411, {"error": "Content-Length header is required."})
                self._audit(411, 0, started)
                return
            try:
                content_length = int(content_length_raw)
            except ValueError:
                self._send_json(400, {"error": "Invalid Content-Length."})
                self._audit(400, 0, started)
                return
            if content_length <= 0:
                self._send_json(400, {"error": "Audio payload is empty."})
                self._audit(400, 0, started)
                return
            if content_length > config.max_bytes:
                self._send_json(413, {"error": "Audio payload exceeds size limit."})
                self._audit(413, content_length, started)
                return

            audio_bytes = self.rfile.read(content_length)
            if len(audio_bytes) != content_length:
                self._send_json(400, {"error": "Truncated audio payload."})
                self._audit(400, len(audio_bytes), started)
                return

            acquired = config.semaphore.acquire(blocking=True, timeout=min(5.0, config.timeout_secs))
            if not acquired:
                self._send_json(429, {"error": "Voice worker is busy."})
                self._audit(429, len(audio_bytes), started)
                return

            language = sanitize_language(self.headers.get("X-Voice-Language"))
            ext = sanitize_ext(self.headers.get("X-Voice-Ext"))
            deadline = time.monotonic() + config.timeout_secs

            try:
                # Ephemeral directory deleted unconditionally BEFORE sending the HTTP response.
                with tempfile.TemporaryDirectory(prefix="swarmhub-vw-") as tmp:
                    tmp_dir = Path(tmp)
                    in_path = tmp_dir / f"input.{ext}"
                    in_path.write_bytes(audio_bytes)

                    remaining = deadline - time.monotonic()
                    if remaining <= 0:
                        raise TimeoutError("Timed out before transcription.")

                    duration_secs: Optional[float] = None
                    if not config.skip_ffmpeg:
                        duration_secs = probe_duration_secs(config.ffprobe_bin, in_path, remaining)
                        if duration_secs is not None and duration_secs > config.max_duration_secs:
                            raise ValueError("Audio duration exceeds limit.")

                        remaining = deadline - time.monotonic()
                        if remaining <= 0:
                            raise TimeoutError("Timed out before conversion.")
                        wav_path = tmp_dir / "converted.wav"
                        convert_to_wav(config.ffmpeg_bin, in_path, wav_path, remaining)
                    else:
                        wav_path = in_path

                    remaining = deadline - time.monotonic()
                    if remaining <= 0:
                        raise TimeoutError("Timed out before inference.")

                    if config.transcribe_fn is None:
                        raise RuntimeError("No transcription backend configured.")

                    text, det_lang = config.transcribe_fn(wav_path, language, remaining)
                    duration_ms = int(round((duration_secs or 0.0) * 1000.0))

                self._send_json(200, {"text": text, "language": det_lang, "duration_ms": duration_ms})
                self._audit(200, len(audio_bytes), started)
            except ValueError as exc:
                self._send_json(400, {"error": str(exc)})
                self._audit(400, len(audio_bytes), started)
            except TimeoutError:
                self._send_json(504, {"error": "Transcription timed out."})
                self._audit(504, len(audio_bytes), started)
            except Exception:
                self._send_json(502, {"error": "Transcription engine failed."})
                self._audit(502, len(audio_bytes), started)
            finally:
                config.semaphore.release()

        def _audit(self, status: int, nbytes: int, started: float) -> None:
            elapsed_ms = int(round((time.monotonic() - started) * 1000.0))
            # Never log transcript text, filenames, or audio contents.
            config.log_fn(f"POST /transcribe status={status} bytes={nbytes} elapsed_ms={elapsed_ms}")

    return VoiceWorkerHandler


def create_server(config: WorkerConfig) -> ThreadingHTTPServer:
    handler = make_handler(config)
    server = ThreadingHTTPServer((config.host, config.port), handler)
    server.daemon_threads = True
    return server


def parse_args(argv: Optional[list[str]] = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(description="SwarmHub local HTTP voice transcription worker")
    p.add_argument("--host", default=os.environ.get("SWARMHUB_VOICE_WORKER_HOST", "127.0.0.1"))
    p.add_argument("--port", type=int, default=int(os.environ.get("SWARMHUB_VOICE_WORKER_PORT", "8791")))
    p.add_argument("--token-file", required=True, help="Path to 0600 file containing Bearer token")
    p.add_argument("--model", required=True, help="Path to ggml Whisper model (e.g. ggml-large-v3-turbo-q5_0.bin)")
    p.add_argument("--whisper-server-bin", default=os.environ.get("WHISPER_SERVER_BIN", "/opt/homebrew/bin/whisper-server"))
    p.add_argument("--ffmpeg-bin", default=os.environ.get("FFMPEG_BIN", "/opt/homebrew/bin/ffmpeg"))
    p.add_argument("--ffprobe-bin", default=os.environ.get("FFPROBE_BIN", "/opt/homebrew/bin/ffprobe"))
    p.add_argument("--threads", type=int, default=int(os.environ.get("SWARMHUB_VOICE_WORKER_THREADS", "4")))
    p.add_argument("--max-bytes", type=int, default=DEFAULT_MAX_BYTES)
    p.add_argument("--max-duration-secs", type=float, default=DEFAULT_MAX_DURATION_SECS)
    p.add_argument("--timeout-secs", type=float, default=DEFAULT_TIMEOUT_SECS)
    p.add_argument("--concurrency", type=int, default=DEFAULT_CONCURRENCY)
    return p.parse_args(argv)


def main(argv: Optional[list[str]] = None) -> int:
    args = parse_args(argv)
    if not is_allowed_bind_host(args.host):
        sys.stderr.write(
            f"ERROR: Refusing to bind to '{args.host}'. Use loopback (127.0.0.1/::1) or a Tailscale IP (100.64.0.0/10).\n"
        )
        return 2
    try:
        token = load_token_from_0600_file(Path(args.token_file))
    except Exception as exc:
        sys.stderr.write(f"ERROR: Token file rejected: {exc}\n")
        return 2

    backend = WhisperServerBackend(
        whisper_server_bin=args.whisper_server_bin,
        model_path=args.model,
        ffmpeg_bin=args.ffmpeg_bin,
        ffprobe_bin=args.ffprobe_bin,
        threads=args.threads,
    )
    sys.stderr.write("Loading Whisper model into whisper-server...\n")
    backend.start()

    config = WorkerConfig(
        host=args.host,
        port=args.port,
        token=token,
        max_bytes=args.max_bytes,
        max_duration_secs=args.max_duration_secs,
        timeout_secs=args.timeout_secs,
        concurrency=args.concurrency,
        ffmpeg_bin=args.ffmpeg_bin,
        ffprobe_bin=args.ffprobe_bin,
        transcribe_fn=backend.transcribe_wav,
    )
    server = create_server(config)
    sys.stderr.write(f"SwarmHub voice worker listening on http://{args.host}:{args.port}/transcribe\n")

    def _shutdown(_signum, _frame) -> None:
        threading.Thread(target=server.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, _shutdown)
    signal.signal(signal.SIGINT, _shutdown)
    try:
        server.serve_forever()
    finally:
        server.server_close()
        backend.stop()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
