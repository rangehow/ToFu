// Linux desktop archives and Debian packages must describe the staged runtime,
// including when the build host runs a different CPU architecture.
import {closeSync, openSync, readdirSync, readSync} from 'node:fs';
import {join} from 'node:path';

function elfArch(path) {
  const fd = openSync(path, 'r');
  try {
    // ELF64 little-endian header through e_machine. Accept ET_EXEC and PIE.
    const header = Buffer.alloc(20);
    if (readSync(fd, header) === header.length && header.toString('latin1', 0, 6) === '\x7fELF\x02\x01' &&
        [2, 3].includes(header.readUInt16LE(16))) {
      switch (header.readUInt16LE(18)) {
        case 62: return 'x86_64';
        case 183: return 'aarch64';
      }
    }
    throw new Error(`Unsupported Linux executable: ${path}`);
  } finally {
    closeSync(fd);
  }
}

const root = process.argv[2];
const arch = elfArch(join(root, 'Tofu'));
const bin = join(root, 'bin');
for (const name of readdirSync(bin)) {
  if (name === 'tofu' || name.startsWith('tofu-')) {
    if (elfArch(join(bin, name)) !== arch) throw new Error(`Expected ${arch} executable: ${name}`);
  }
}
console.log(arch);
