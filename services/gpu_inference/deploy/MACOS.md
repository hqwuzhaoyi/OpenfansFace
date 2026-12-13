# macOS Apple Silicon (CoreML + OCR) Stateless Inference Node

This template deploys a stateless image-only inference server on macOS `arm64` (tested target: `momoko@192.168.2.45`, Apple M4, 32 GiB RAM) with zero media mounts, zero database access, and zero business credentials.

## Layout on `.45`

- Code bundle: `~/.openfans/face-inference/current/services/gpu_inference`
- Managed Python 3.12 venv: `~/.openfans/face-inference/venv` (via `uv`, isolated from Homebrew Python 3.14+)
- Bearer token (mode `0600`, never printed or committed): `~/.openfans/inference-token`
- Content-addressed ONNX weights:
  - Detector: `~/.openfans/models/5838f7fe053675b1c7a08b633df49e7af5495cee0493c7dcf6697200b85b5b91/det_10g.onnx`
  - Recognizer (auto-discovered by `Detector` relative to detector path): `~/.openfans/models/4c06341c33c2ca1f86781dab0e829f88ad5b64be9fba56e56bc9ebdefc619e43/w600k_r50.onnx`
- PaddleX cache: `~/.openfans/paddlex-cache`
- Logs: `~/.openfans/logs/face-inference.{stdout,stderr}.log`
- LaunchAgent: `~/Library/LaunchAgents/com.openfans.face-inference.plist`

## Setup & Lifecycle

```sh
# 1. Stage models (verify SHA-256 matches DET_SHA and REC_SHA)
# 2. Install Python 3.12 runtime, copy code, generate mode-0600 token, validate plist, and bootstrap:
bash services/gpu_inference/deploy/macos-setup.sh

# Dry-run without mutating the host:
bash services/gpu_inference/deploy/macos-setup.sh --dry-run

# Verify installed host invariants:
bash services/gpu_inference/deploy/macos-setup.sh --verify-only
```

## Rollback on `.45`

```sh
launchctl bootout "gui/$(id -u)" ~/Library/LaunchAgents/com.openfans.face-inference.plist
rm -f ~/Library/LaunchAgents/com.openfans.face-inference.plist
```

## `gpu-vm` Wiring (Plan A)

- **Offload OCR (`POST /v1/ocr`) to `.45`**:
  - `PROCESSING_OCR_URL=http://192.168.2.45:8921`
  - `PROCESSING_OCR_TOKEN=<token from ~/.openfans/inference-token>`
  - `PROCESSING_OCR_PRIVATE_HTTP=1`
- **Multi-node Face Pool (`POST /v1/detect`, `.43` CUDA + `.45` CoreML)**:
  - `PROCESSING_FACE_BACKEND=gpu-detection`
  - `PROCESSING_GPU_URLS=http://192.168.2.43:8921,http://192.168.2.45:8921`
  - `PROCESSING_GPU_TOKENS=<token-43>,<token-45>`
  - `PROCESSING_GPU_PRIVATE_HTTP=1`
