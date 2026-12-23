/**
 * Pure zero-dependency ANSI SGR terminal stream parser & bounded scrollback buffer.
 *
 * Converts raw PTY chunks (including `\r`, `\n`, `\x08`, and CSI/OSC sequences)
 * into typed `AnsiLine[]` for safe declarative `lit-html` rendering (zero `innerHTML`).
 */

export interface AnsiStyle {
  readonly fg?: string;
  readonly bold?: boolean;
  readonly dim?: boolean;
  readonly italic?: boolean;
  readonly underline?: boolean;
}

export interface AnsiSpan {
  readonly text: string;
  readonly style: AnsiStyle;
}

export interface AnsiLine {
  readonly id: number;
  readonly spans: readonly AnsiSpan[];
  readonly plainText: string;
}

const ANSI_16_CLASS: Readonly<Record<number, string>> = Object.freeze({
  30: 'black',
  31: 'red',
  32: 'green',
  33: 'yellow',
  34: 'blue',
  35: 'magenta',
  36: 'cyan',
  37: 'white',
  90: 'bright-black',
  91: 'bright-red',
  92: 'bright-green',
  93: 'bright-yellow',
  94: 'bright-blue',
  95: 'bright-magenta',
  96: 'bright-cyan',
  97: 'bright-white',
});

// Strip OSC sequences (`ESC ] ... BEL` or `ESC ] ... ESC \`) cleanly.
// eslint-disable-next-line no-control-regex
const OSC_RE = /\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)/g;
// Match CSI sequences (`ESC [ params cmd`).
// eslint-disable-next-line no-control-regex
const CSI_RE = /\x1b\[([0-9;?]*)([A-Za-z])/g;

function applySgrCodes(current: AnsiStyle, params: string): AnsiStyle {
  const codes = params
    ? params.split(';').map((p) => Number.parseInt(p || '0', 10))
    : [0];
  let next: { fg?: string; bold?: boolean; dim?: boolean; italic?: boolean; underline?: boolean } = { ...current };
  for (let i = 0; i < codes.length; i += 1) {
    const code = codes[i];
    if (!Number.isFinite(code) || code === 0) {
      next = {};
    } else if (code === 1) {
      next.bold = true;
    } else if (code === 2) {
      next.dim = true;
    } else if (code === 3) {
      next.italic = true;
    } else if (code === 4) {
      next.underline = true;
    } else if (code === 22) {
      delete next.bold;
      delete next.dim;
    } else if (code === 23) {
      delete next.italic;
    } else if (code === 24) {
      delete next.underline;
    } else if (code === 39) {
      delete next.fg;
    } else if (ANSI_16_CLASS[code]) {
      next.fg = ANSI_16_CLASS[code];
    } else if (code === 38 && codes[i + 1] === 5 && i + 2 < codes.length) {
      // 256-color map basic 0-15 into semantic classes
      const idx = codes[i + 2];
      if (idx >= 0 && idx <= 7) next.fg = ANSI_16_CLASS[30 + idx];
      else if (idx >= 8 && idx <= 15) next.fg = ANSI_16_CLASS[90 + (idx - 8)];
      i += 2;
    } else if (code === 38 && codes[i + 1] === 2 && i + 4 < codes.length) {
      i += 4;
    }
  }
  return next;
}

function sameStyle(a: AnsiStyle, b: AnsiStyle): boolean {
  return a.fg === b.fg
    && Boolean(a.bold) === Boolean(b.bold)
    && Boolean(a.dim) === Boolean(b.dim)
    && Boolean(a.italic) === Boolean(b.italic)
    && Boolean(a.underline) === Boolean(b.underline);
}

export class AnsiTerminalBuffer {
  private lines: Array<{ id: number; spans: AnsiSpan[]; plain: string }> = [];
  private activeStyle: AnsiStyle = {};
  private nextId = 1;
  private readonly maxLines: number;

  constructor(maxLines = 2000) {
    this.maxLines = Math.max(50, maxLines);
    this.lines.push({ id: this.nextId++, spans: [], plain: '' });
  }

  clear(): void {
    this.lines = [{ id: this.nextId++, spans: [], plain: '' }];
    this.activeStyle = {};
  }

  write(chunk: string): void {
    if (!chunk) return;
    const cleaned = chunk.replace(OSC_RE, '');
    let cursor = 0;
    CSI_RE.lastIndex = 0;
    let match: RegExpExecArray | null;
    while ((match = CSI_RE.exec(cleaned)) !== null) {
      if (match.index > cursor) {
        this.appendPlain(cleaned.slice(cursor, match.index));
      }
      const params = match[1];
      const cmd = match[2];
      if (cmd === 'm') {
        this.activeStyle = applySgrCodes(this.activeStyle, params);
      } else if (cmd === 'J' && (params === '2' || params === '3')) {
        this.clear();
      } else if (cmd === 'K') {
        const cur = this.currentLine();
        cur.spans = [];
        cur.plain = '';
      }
      cursor = match.index + match[0].length;
    }
    if (cursor < cleaned.length) {
      this.appendPlain(cleaned.slice(cursor));
    }
  }

  private currentLine() {
    if (this.lines.length === 0) {
      this.lines.push({ id: this.nextId++, spans: [], plain: '' });
    }
    return this.lines[this.lines.length - 1];
  }

  private pushNewLine(): void {
    this.lines.push({ id: this.nextId++, spans: [], plain: '' });
    if (this.lines.length > this.maxLines) {
      this.lines.splice(0, this.lines.length - this.maxLines);
    }
  }

  private appendTextSegment(segment: string): void {
    if (!segment) return;
    const line = this.currentLine();
    line.plain += segment;
    const last = line.spans[line.spans.length - 1];
    if (last && sameStyle(last.style, this.activeStyle)) {
      line.spans[line.spans.length - 1] = { text: last.text + segment, style: last.style };
    } else {
      line.spans.push({ text: segment, style: { ...this.activeStyle } });
    }
  }

  private appendPlain(text: string): void {
    let seg = '';
    const flush = () => {
      if (seg) {
        this.appendTextSegment(seg);
        seg = '';
      }
    };
    for (let i = 0; i < text.length; i += 1) {
      const ch = text[i];
      if (ch === '\n') {
        flush();
        this.pushNewLine();
      } else if (ch === '\r') {
        flush();
        if (text[i + 1] === '\n') {
          this.pushNewLine();
          i += 1;
        } else {
          const line = this.currentLine();
          line.spans = [];
          line.plain = '';
        }
      } else if (ch === '\x08') {
        flush();
        const line = this.currentLine();
        if (line.plain.length > 0) {
          line.plain = line.plain.slice(0, -1);
          const last = line.spans[line.spans.length - 1];
          if (last) {
            if (last.text.length <= 1) line.spans.pop();
            else line.spans[line.spans.length - 1] = { ...last, text: last.text.slice(0, -1) };
          }
        }
      } else if (ch === '\x07' || ch === '\x1b') {
        // Ignore stray bell / escape bytes
      } else {
        seg += ch;
      }
    }
    flush();
  }

  getLines(): AnsiLine[] {
    return this.lines.map((l) => ({
      id: l.id,
      spans: l.spans.slice(),
      plainText: l.plain,
    }));
  }

  getTailText(maxLines = 60): string {
    return this.lines
      .slice(-Math.max(1, maxLines))
      .map((l) => l.plain)
      .join('\n')
      .trim();
  }
}

export function stripAnsi(raw: string): string {
  return raw.replace(OSC_RE, '').replace(CSI_RE, '');
}
