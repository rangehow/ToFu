/** Shared TypeScript contracts and pure helpers for Interactive Slide Deck Studio & Video Theater. */
import { t, type I18nKey } from "../../../i18n";

export interface SlideStudioApi {
  cinemaFileUrl(convId: string, filePath: string): string;
  cinemaSlidesManifest?(convId: string, filePath: string): Promise<unknown>;
  cinemaSlidesPageHtmlUrl?(convId: string, filePath: string, page: number, rev?: number): string;
  cinemaSlidesPatch?(body: Record<string, unknown>): Promise<unknown>;
  cinemaSlidesToVideo?(body: Record<string, unknown>): Promise<unknown>;
  cinemaVideoSubtitles?(convId: string, filePath: string): Promise<unknown>;
  cinemaVideoSubtitlesSave?(body: Record<string, unknown>): Promise<unknown>;
}

export interface ChartSeriesManifest {
  name?: string;
  values?: number[];
  color?: string;
}

export interface SlideElementManifest {
  elementId?: string;
  elementType?: string;
  bounds?: number[];
  text?: string | null;
  style?: {
    style?: string | null;
    fontSize?: number | null;
    color?: string | null;
    bold?: boolean | null;
    italic?: boolean | null;
    lineHeight?: number | null;
    align?: string | null;
    alignPair?: string[] | null;
  };
  chart?: {
    chartType?: string;
    title?: string;
    categories?: string[];
    series?: ChartSeriesManifest[];
    showLegend?: boolean;
    showValues?: boolean;
  };
  table?: {
    rows?: string[][];
  };
  shape?: {
    shapeName?: string;
    fill?: string;
    border?: string;
    borderWidth?: number;
    opacity?: number;
    text?: string;
  };
  image?: {
    src?: string;
    fit?: string;
    borderRadius?: number;
    opacity?: number;
    alt?: string;
  };
}

export interface SlidePageManifest {
  page?: number;
  title?: string;
  layout?: string;
  background?: string;
  notes?: string;
  elements?: SlideElementManifest[];
}

export interface ThemePresetManifest {
  id?: string;
  name?: string;
  label?: string;
  colors?: Record<string, string>;
}

export interface DeckHistoryManifest {
  version?: number;
  cursor?: number;
  total?: number;
  can_undo?: boolean;
  can_redo?: boolean;
  versions?: { version?: number; label?: string; current?: boolean }[];
}

export interface DeckManifest {
  ok?: boolean;
  editable?: boolean;
  title?: string;
  width?: number;
  height?: number;
  slide_count?: number;
  theme_preset?: string | null;
  theme_colors?: Record<string, string>;
  available_themes?: ThemePresetManifest[];
  history?: DeckHistoryManifest;
  pages?: SlidePageManifest[];
  pptx_qa?: { ok?: boolean; issues?: unknown[]; warnings?: unknown[]; slide_count?: number };
  rel_path?: string;
}

export interface VideoSubtitleCue {
  index?: number;
  id?: string;
  page?: number | null;
  title?: string | null;
  speaker?: string | null;
  voice?: string | null;
  start_s: number;
  end_s: number;
  text: string;
}

export interface VideoSubtitlesPayload {
  ok?: boolean;
  video_path?: string;
  vtt_path?: string | null;
  srt_path?: string | null;
  can_redub?: boolean;
  deck_path?: string | null;
  cues?: VideoSubtitleCue[];
}

export function unwrap<T>(resp: unknown): T | null {
  if (!resp || typeof resp !== "object") return null;
  const rec = resp as Record<string, unknown>;
  if (rec.data && typeof rec.data === "object") return rec.data as T;
  return rec as T;
}

export function safeHex(v: unknown): string {
  const s = typeof v === "string" ? v.trim() : "";
  return /^#[0-9a-fA-F]{3,8}$/.test(s) ? s : "";
}

export function safeColorOrToken(v: unknown): string {
  const s = typeof v === "string" ? v.trim() : "";
  if (/^#[0-9a-fA-F]{3,8}$/.test(s)) return s;
  if (/^\$[a-zA-Z0-9_-]{1,24}$/.test(s)) return s;
  return "";
}

export function baseName(p: string): string {
  const parts = p.replace(/\\/g, "/").split("/");
  return parts[parts.length - 1] || p;
}

export function estimateSpokenSeconds(text: string): number {
  const clean = text.trim();
  if (!clean) return 0;
  let cjk = 0;
  let words = 0;
  let inWord = false;
  for (const ch of clean) {
    const code = ch.codePointAt(0) || 0;
    if ((code >= 0x4e00 && code <= 0x9fff) || (code >= 0x3040 && code <= 0x30ff) || (code >= 0xac00 && code <= 0xd7af)) {
      cjk += 1;
      inWord = false;
    } else if (/[A-Za-z0-9]/.test(ch)) {
      if (!inWord) {
        words += 1;
        inWord = true;
      }
    } else {
      inWord = false;
    }
  }
  return Math.max(1, Math.round((cjk / 4.2 + words / 2.6) * 10) / 10);
}

/** Resolve host CSS token accent color at runtime (zero hardcoded hex in TS). */
export function resolveAccentTokenColor(doc: Document): string {
  try {
    const val = doc.defaultView?.getComputedStyle(doc.documentElement).getPropertyValue("--accent").trim();
    if (val) return val;
  } catch {
    // Non-DOM fallback
  }
  return "currentColor";
}

export function tr(key: I18nKey, params?: Record<string, string | number>): string {
  return t(key as never, params as never);
}
