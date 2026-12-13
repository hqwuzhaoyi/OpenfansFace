#!/usr/bin/env bash
set -euo pipefail

DET_SHA="5838f7fe053675b1c7a08b633df49e7af5495cee0493c7dcf6697200b85b5b91"
REC_SHA="4c06341c33c2ca1f86781dab0e829f88ad5b64be9fba56e56bc9ebdefc619e43"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../../.." && pwd)"

DRY_RUN=0
VERIFY_ONLY=0
NO_BOOTSTRAP=0
BIND_HOST="192.168.2.45"
BIND_PORT="8921"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --dry-run)
      DRY_RUN=1
      shift
      ;;
    --verify-only)
      VERIFY_ONLY=1
      shift
      ;;
    --no-bootstrap)
      NO_BOOTSTRAP=1
      shift
      ;;
    --source-dir)
      REPO_ROOT="$2"
      shift 2
      ;;
    --host)
      BIND_HOST="$2"
      shift 2
      ;;
    --port)
      BIND_PORT="$2"
      shift 2
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 2
      ;;
  esac
done

BASE_DIR="${HOME}/.openfans"
APP_DIR="${BASE_DIR}/face-inference"
CURRENT_DIR="${APP_DIR}/current"
VENV_DIR="${APP_DIR}/venv"
MODELS_DIR="${BASE_DIR}/models"
DET_MODEL="${MODELS_DIR}/${DET_SHA}/det_10g.onnx"
REC_MODEL="${MODELS_DIR}/${REC_SHA}/w600k_r50.onnx"
TOKEN_FILE="${BASE_DIR}/inference-token"
PLIST_SRC="${SCRIPT_DIR}/com.openfans.face-inference.plist"
PLIST_DST="${HOME}/Library/LaunchAgents/com.openfans.face-inference.plist"

run_cmd() {
  if [[ "${DRY_RUN}" -eq 1 ]]; then
    printf '[dry-run]'
    printf ' %q' "$@"
    printf '\n'
    return 0
  fi
  "$@"
}

verify_sha256() {
  local file="$1"
  local expected="$2"
  local actual
  if [[ ! -f "${file}" ]]; then
    echo "MISSING model file: ${file}" >&2
    return 1
  fi
  actual="$(shasum -a 256 "${file}" | awk '{print $1}')"
  if [[ "${actual}" != "${expected}" ]]; then
    echo "SHA-256 mismatch for ${file}: expected ${expected}, got ${actual}" >&2
    return 1
  fi
  echo "OK ${file} sha256=${actual}"
}

if [[ "${VERIFY_ONLY}" -eq 1 ]]; then
  echo "=== Verify macOS stateless inference host ==="
  plutil -lint "${PLIST_DST}"
  verify_sha256 "${DET_MODEL}" "${DET_SHA}"
  verify_sha256 "${REC_MODEL}" "${REC_SHA}"
  if [[ ! -f "${TOKEN_FILE}" ]]; then
    echo "MISSING token file: ${TOKEN_FILE}" >&2
    exit 1
  fi
  PYTHONPATH="${CURRENT_DIR}" "${VENV_DIR}/bin/python" -c "
import os, pathlib, onnxruntime as ort
from services.gpu_inference.model import ResourcePolicy
p = pathlib.Path('${TOKEN_FILE}')
assert (p.stat().st_mode & 0o077) == 0, 'token file must be mode 0600'
assert 'CoreMLExecutionProvider' in ort.get_available_providers(), ort.get_available_providers()
sample = ResourcePolicy(min_free_mib=2048).sample()
assert sample.get('available') is True and sample.get('platform') == 'darwin', sample
print('CoreML + darwin telemetry preflight OK:', sample)
"
  exit 0
fi

if [[ "${DRY_RUN}" -eq 1 ]]; then
  echo "=== Dry-run: macOS CoreML + OCR stateless node setup ==="
  echo "Source repo: ${REPO_ROOT}"
  echo "Install root: ${APP_DIR}"
  echo "Bind target: ${BIND_HOST}:${BIND_PORT}"
  echo "Expected detector: ${DET_MODEL}"
  echo "Expected recognizer: ${REC_MODEL}"
fi

if ! command -v uv >/dev/null 2>&1; then
  echo "ERROR: uv is required on PATH" >&2
  exit 1
fi

run_cmd mkdir -p "${BASE_DIR}" "${APP_DIR}" "${CURRENT_DIR}/services" "${BASE_DIR}/logs" "${BASE_DIR}/paddlex-cache" "${MODELS_DIR}/${DET_SHA}" "${MODELS_DIR}/${REC_SHA}" "${HOME}/Library/LaunchAgents"
run_cmd chmod 700 "${BASE_DIR}"

run_cmd uv python install 3.12
run_cmd uv venv --python 3.12 "${VENV_DIR}"

# Install CoreML-capable ONNX Runtime, InsightFace, OpenCV, Pillow, and PaddleOCR
run_cmd uv pip install --python "${VENV_DIR}/bin/python" \
  "onnxruntime>=1.22,<1.25" \
  "insightface==2.1" \
  "numpy==1.26.4" \
  "opencv-python==4.11.0.86" \
  "Pillow>=11.3,<13" \
  "paddleocr==3.3.2" \
  "paddlepaddle==3.2.2"

if [[ "${DRY_RUN}" -eq 0 ]]; then
  rm -rf "${CURRENT_DIR}/services/gpu_inference"
  cp -R "${REPO_ROOT}/services/gpu_inference" "${CURRENT_DIR}/services/gpu_inference"
  touch "${CURRENT_DIR}/services/__init__.py"

  if [[ ! -f "${TOKEN_FILE}" ]]; then
    umask 077
    openssl rand -hex 32 > "${TOKEN_FILE}"
  fi
  chmod 0600 "${TOKEN_FILE}"

  verify_sha256 "${DET_MODEL}" "${DET_SHA}"
  verify_sha256 "${REC_MODEL}" "${REC_SHA}"

  sed -e "s|/Users/momoko|${HOME}|g" -e "s|192.168.2.45|${BIND_HOST}|g" -e "s|<string>8921</string>|<string>${BIND_PORT}</string>|g" \
    "${PLIST_SRC}" > "${PLIST_DST}"
  chmod 0644 "${PLIST_DST}"
  plutil -lint "${PLIST_DST}"

  if [[ "${NO_BOOTSTRAP}" -eq 0 ]]; then
    UID_NUM="$(id -u)"
    launchctl bootout "gui/${UID_NUM}" "${PLIST_DST}" >/dev/null 2>&1 || true
    launchctl bootstrap "gui/${UID_NUM}" "${PLIST_DST}"
    launchctl kickstart -k "gui/${UID_NUM}/com.openfans.face-inference"
  fi
else
  run_cmd cp -R "${REPO_ROOT}/services/gpu_inference" "${CURRENT_DIR}/services/gpu_inference"
  run_cmd cp "${PLIST_SRC}" "${PLIST_DST}"
  run_cmd plutil -lint "${PLIST_DST}"
fi

echo "Done. Verify readiness against http://${BIND_HOST}:${BIND_PORT}/health/ready using ${TOKEN_FILE}."
