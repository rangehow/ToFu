"""compressImage downscales only above the server's long-side cap.

Owner report: screenshots looked soft. The browser used to re-encode every
image whose long side exceeded 1600 px, even when no downscale was needed.
The harness drives the shipped ``compressImage`` in a Node VM and counts
canvas encodes: zero at or below the cap, exactly one above it.
"""

from __future__ import annotations

import os
import shutil
import subprocess
from pathlib import Path

import pytest

from tests._jsdom import skip_or_fail

pytestmark = pytest.mark.unit

ROOT = Path(__file__).resolve().parents[2]
UPLOAD_SOURCE = ROOT / 'frontend/src/runtime/sections/upload.js'


def test_compress_image_encodes_only_when_downscaling():
    node = os.environ.get('PLAYWRIGHT_NODEJS_PATH', 'node')
    if shutil.which(node) is None:
        skip_or_fail('node is not available')

    script = r'''
const fs = require('node:fs');
const vm = require('node:vm');
const SOURCE = fs.readFileSync(process.argv[1], 'utf8');
const INPUT_B64 = Buffer.from('original-image-bytes').toString('base64');
const RESIZED_B64 = Buffer.from('resized-image-bytes').toString('base64');

let dims = { width: 1713, height: 1419 };
let canvas = null;
let canvasCount = 0;
let drawCount = 0;

class FakeImage {
  set src(value) {
    this.width = dims.width;
    this.height = dims.height;
    this.onload();
  }
}

class FakeFileReader {
  readAsDataURL(file) {
    this.result = 'data:' + file.type + ';base64,' + INPUT_B64;
    this.onload({ target: this });
  }
}

const sandbox = {
  console,
  runtimeScope: { _uploadShrinkPolicy: {
    max_long_side_px: 2048, jpeg_quality: 90,
    skip_long_side_px: 1600, skip_max_bytes: 400 * 1024,
  } },
  sessionStorage: { getItem: () => null, setItem: () => {}, removeItem: () => {} },
  document: {
    addEventListener() {},
    createElement(tag) {
      if (tag !== 'canvas') throw new Error('unexpected element ' + tag);
      canvas = {
        width: 0, height: 0,
        getContext() { return { drawImage() { drawCount += 1; } }; },
        toDataURL(type, quality) {
          canvasCount += 1;
          this.type = type;
          this.quality = quality;
          return 'data:' + type + ';base64,' + RESIZED_B64;
        },
      };
      return canvas;
    },
  },
  FileReader: FakeFileReader,
  Image: FakeImage,
  setTimeout,
};
sandbox.window = sandbox;
vm.createContext(sandbox);
vm.runInContext(SOURCE, sandbox);

const checks = [];
function check(name, condition) {
  if (!condition) throw new Error('FAIL ' + name);
  checks.push('PASS ' + name);
}

(async () => {
  // 1. 1713x1419 JPEG screenshot: inside the cap -> exact source bytes.
  dims = { width: 1713, height: 1419 };
  let result = await sandbox.compressImage({ type: 'image/jpeg' }, 0);
  check('within_cap_keeps_source_bytes',
        result.base64 === INPUT_B64 && result.mediaType === 'image/jpeg');
  check('within_cap_skips_canvas', canvasCount === 0 && drawCount === 0);

  // 2. 4000x3000 PNG: one canvas encode, capped, still lossless PNG.
  dims = { width: 4000, height: 3000 };
  result = await sandbox.compressImage({ type: 'image/png' }, 0);
  check('oversized_png_encoded_once', canvasCount === 1 && drawCount === 1);
  check('oversized_png_capped', canvas.width === 2048 && canvas.height === 1536);
  check('oversized_png_stays_png',
        canvas.type === 'image/png' && result.mediaType === 'image/png');
  check('oversized_png_returns_encoded_bytes', result.base64 === RESIZED_B64);

  // 3. User cap 1024 tightens a 1713 JPEG -> one JPEG encode at q0.9.
  dims = { width: 1713, height: 1419 };
  canvasCount = 0;
  drawCount = 0;
  result = await sandbox.compressImage({ type: 'image/jpeg' }, 1024);
  check('user_cap_resizes_once',
        canvasCount === 1 && canvas.width === 1024 && canvas.height === 848);
  check('user_cap_uses_server_quality',
        canvas.type === 'image/jpeg' && canvas.quality === 0.9);

  console.log(checks.join('\n'));
})().catch(error => { console.error(error.stack || error); process.exitCode = 1; });
'''

    result = subprocess.run(
        [node, '-e', script, str(UPLOAD_SOURCE)],
        cwd=ROOT, capture_output=True, text=True, timeout=30)
    assert result.returncode == 0, result.stdout + result.stderr
    assert result.stdout.count('PASS ') == 8, result.stdout
