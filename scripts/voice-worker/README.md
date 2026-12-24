# SwarmHub Local HTTP Voice Worker

Keeps Whisper (`ggml-large-v3-turbo-q5_0.bin`) loaded in memory via `whisper-server` on an Apple Silicon Mac (e.g. a dedicated worker host) and serves `HerdrWorkspace`'s `LocalHttp` engine over loopback or Tailscale.

## Why Whisper large-v3-turbo q5_0

Benchmarked on 30 real Polish FLEURS clips, 10 real English FLEURS clips, and 8 Polish sentences with English technical terms:
- **Polish FLEURS (30 clips)**: 5.72% WER (vs 7.80% for Parakeet TDT 0.6B v3 int8 ONNX, 39.17% for Whisper base).
- **Polish + English tech terms (8 clips)**: 21.98% WER (vs 31.87% for Parakeet, 56.04% for Whisper base).
- **Peak memory**: ~882 MB RSS (~547 MB model on disk).

## Security & privacy properties

- **Bind restriction**: refuses to start unless `--host` is loopback (`127.0.0.1`, `::1`, `localhost`) or a Tailscale CGNAT IP (`100.64.0.0/10`).
- **Authentication**: requires `Authorization: Bearer <token>`, read from a `0600` file (`--token-file`). Startup fails if group/other permissions are set.
- **Limits**: 10 MiB max payload (`413`), 310 s max audio duration (`400`, matching the 300 s app limit + 10 s server tolerance), 140 s timeout (`504`), max 2 concurrent requests (`429`).
- **No retention, no text logs**: audio is written inside an ephemeral `TemporaryDirectory` deleted immediately on completion/error; logs contain only status, byte count, and elapsed ms — never audio or transcript text.

## Setup on the worker Mac

1. **Install dependencies** (Homebrew):
   ```sh
   brew install ffmpeg whisper-cpp
   ```
   (Uses standard macOS `/usr/bin/python3`; no extra Python packages needed.)

2. **Download the model** (~547 MB):
   ```sh
   mkdir -p ~/.local/share/swarmhub/models
   curl -L -o ~/.local/share/swarmhub/models/ggml-large-v3-turbo-q5_0.bin \
     https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo-q5_0.bin
   ```

3. **Create a shared `0600` token file** (copy the exact same file with `chmod 600` onto the workspace server host too):
   ```sh
   mkdir -p ~/.config/swarmhub
   umask 077
   openssl rand -hex 32 > ~/.config/swarmhub/voice-worker.token
   chmod 600 ~/.config/swarmhub/voice-worker.token
   ```

4. **Test manually before installing launchd**:
   ```sh
   python3 scripts/voice-worker/voice_worker.py \
     --host 127.0.0.1 --port 8791 \
     --token-file ~/.config/swarmhub/voice-worker.token \
     --model ~/.local/share/swarmhub/models/ggml-large-v3-turbo-q5_0.bin
   ```

5. **Install as a launchd user agent**:
   Copy `com.swarmhub.voice-worker.plist.template` to `~/Library/LaunchAgents/com.swarmhub.voice-worker.plist`, replace `__USER__` and `__TAILSCALE_IPV4__` (from `tailscale ip -4`), then load:
   ```sh
   launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.swarmhub.voice-worker.plist
   ```

## Configure `HerdrWorkspace` on the workspace server host

Set these environment variables on the workspace server service and restart it:

```sh
SWARMHUB_VOICE_ENGINE=local-http
SWARMHUB_VOICE_LOCAL_URL=http://<WORKER_TAILSCALE_IPV4>:8791/transcribe
SWARMHUB_VOICE_LOCAL_TOKEN_FILE=/Users/<user>/.config/swarmhub/voice-worker.token
```

(`SWARMHUB_VOICE_LOCAL_TOKEN` also works if you prefer passing the token directly in a `0600` launchd plist.)
