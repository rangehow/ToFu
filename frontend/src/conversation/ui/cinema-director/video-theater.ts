/** Fullscreen Media Lightbox & Interactive Video Theater with synced segment
 * subtitle proofreading and incremental single-segment re-dubbing.
 */
import { html, live, nothing, repeat, safeLitRender } from "./lit-render";
import { t } from "../../../i18n";
import {
  unwrap,
  type SlideStudioApi,
  type VideoSubtitleCue,
  type VideoSubtitlesPayload,
} from "./studio-types";

export interface LightboxOptions {
  doc: Document;
  src: string;
  caption: string;
  kind?: "image" | "video";
  vttUrl?: string;
  convId?: string;
  videoPath?: string;
  api?: SlideStudioApi | null;
  showToast?(message: string, type?: string): void;
  onVideoUpdated?(): void;
}

const LIGHTBOX_ID = "cinemaLightbox";
const PLAYBACK_SPEEDS = [0.75, 1, 1.25, 1.5] as const;

type LightboxElement = HTMLElement & {
  __videoTheaterAbort?: AbortController;
};

function fmtTime(sec: number): string {
  const s = Math.max(0, Math.floor(sec));
  const m = Math.floor(s / 60);
  const rem = s % 60;
  return `${String(m).padStart(2, "0")}:${String(rem).padStart(2, "0")}`;
}

export function closeMediaLightbox(doc: Document): void {
  const lb = doc.getElementById(LIGHTBOX_ID) as LightboxElement | null;
  if (lb) {
    lb.__videoTheaterAbort?.abort();
    lb.__videoTheaterAbort = undefined;
    lb.remove();
  }
}

function safeTheaterMediaUrl(raw: string | undefined): string {
  if (!raw) return "";
  const trimmed = raw.trim();
  if (/^(?:https?:|blob:)/i.test(trimmed)) return trimmed;
  if (/^\/(?!\/)/.test(trimmed)) return trimmed;
  if (/^data:image\/(?:png|jpe?g|webp|gif|avif|bmp);base64,/i.test(trimmed)) return trimmed;
  return "";
}

export function openMediaLightbox(opts: LightboxOptions): void {
  const { doc, caption } = opts;
  const src = safeTheaterMediaUrl(opts.src);
  if (!src) return;
  closeMediaLightbox(doc);
  const isVideo = opts.kind === "video";
  let vttUrl = safeTheaterMediaUrl(opts.vttUrl);
  let mediaRev = 1;
  let cues: VideoSubtitleCue[] = [];
  let canRedub = false;
  let busy = false;
  let activeSpeed = 1;

  const AbortCtor = doc.defaultView?.AbortController ?? AbortController;
  const abort = new AbortCtor();
  const { signal } = abort;

  const overlay = doc.createElement("div") as LightboxElement;
  overlay.id = LIGHTBOX_ID;
  overlay.className = `cinema-lightbox${isVideo ? " cinema-lightbox-theater" : ""}`;
  overlay.setAttribute("role", "dialog");
  overlay.setAttribute("aria-modal", "true");
  overlay.setAttribute("aria-label", caption || t("videoTheater.previewAriaLabel"));
  overlay.__videoTheaterAbort = abort;

  const canInspectSubs = Boolean(isVideo && opts.api?.cinemaVideoSubtitles && opts.convId && opts.videoPath);

  safeLitRender(
    html`
      <div class="cinema-lightbox-backdrop" data-cinema-action="close-lightbox"></div>
      <div class="cinema-lightbox-sheet">
        <div class="cinema-lightbox-header">
          <span class="cinema-lightbox-caption">${caption || t("videoTheater.previewFallback")}</span>
          <div class="cinema-lightbox-tools">
            ${isVideo
              ? html`<div class="cinema-speed-group" role="group" aria-label=${t("videoTheater.playbackSpeedAria")}>
                  ${PLAYBACK_SPEEDS.map(
                    (spd) => html`<button
                      type="button"
                      class=${`cinema-tag-chip${spd === activeSpeed ? " active" : ""}`}
                      data-cinema-action="video-speed"
                      data-speed=${String(spd)}
                    >${spd}×</button>`,
                  )}
                </div>`
              : nothing}
            ${isVideo && vttUrl
              ? html`<a class="cinema-btn cinema-btn-secondary" data-theater-vtt-dl href=${vttUrl} download>${t("videoTheater.downloadVtt")}</a>`
              : nothing}
            <a class="cinema-btn cinema-btn-secondary" href=${src} download>${isVideo ? t("videoTheater.downloadVideo") : t("videoTheater.downloadImage")}</a>
            <button type="button" class="cinema-btn cinema-btn-secondary" data-cinema-action="close-lightbox">${t("slideStudio.close")}</button>
          </div>
        </div>
        <div class=${`cinema-lightbox-body${canInspectSubs ? " cinema-theater-split" : ""}`}>
          ${isVideo
            ? html`
                <div class="cinema-theater-stage">
                  <video
                    class="cinema-lightbox-video"
                    data-theater-video
                    src=${src}
                    controls
                    autoplay
                    playsinline
                    crossorigin="use-credentials"
                  >
                    ${vttUrl
                      ? html`<track kind="subtitles" srclang="zh" label=${t("videoTheater.downloadVtt")} src=${vttUrl} default />`
                      : nothing}
                  </video>
                </div>
                ${canInspectSubs
                  ? html`<aside class="cinema-theater-subs" data-theater-subs>
                      <div class="cinema-theater-subs-head"><strong>${t("videoTheater.subtitlesTitle")}</strong></div>
                      <div class="cinema-theater-subs-list" data-theater-subs-list></div>
                      <div class="cinema-theater-subs-actions" data-theater-subs-actions></div>
                    </aside>`
                  : nothing}
              `
            : html`<img class="cinema-lightbox-img" src=${src} alt=${caption} />`}
        </div>
      </div>
    `,
    overlay,
  );
  doc.body.appendChild(overlay);

  if (!canInspectSubs) return;

  const videoEl = overlay.querySelector<HTMLVideoElement>("[data-theater-video]");
  const listEl = overlay.querySelector<HTMLElement>("[data-theater-subs-list]");
  const actionsEl = overlay.querySelector<HTMLElement>("[data-theater-subs-actions]");

  function renderSubtitlesPanel(): void {
    if (!listEl || !actionsEl || signal.aborted) return;
    if (!cues.length) {
      safeLitRender(html`<div class="cinema-drawer-empty">${t("videoTheater.noSubtitles")}</div>`, listEl);
      safeLitRender(nothing, actionsEl);
      return;
    }
    safeLitRender(
      html`${repeat(
        cues,
        (cue, idx) => cue.id ?? `${idx}:${cue.start_s}`,
        (cue, idx) => {
          const badge = cue.page ? `#${cue.page}` : `${idx + 1}`;
          const spk = cue.speaker ? ` · ${cue.speaker}` : "";
          const rangeText = `${fmtTime(cue.start_s)}–${fmtTime(cue.end_s)}`;
          return html`<div
            class="theater-cue-item"
            data-cue-idx=${idx}
            data-cue-start=${cue.start_s}
            data-cue-end=${cue.end_s}
          >
            <div class="theater-cue-meta">
              <button
                type="button"
                class="theater-cue-seek"
                data-theater-seek=${cue.start_s}
                aria-label=${t("videoTheater.seekCueAria", { range: rangeText })}
              >
                <svg width="10" height="10" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><polygon points="6 4 20 12 6 20 6 4"/></svg>
                <span>${rangeText}</span>
              </button>
              <span class="slides-meta-pill">${`${badge}${spk}`}</span>
            </div>
            <textarea
              class="slide-studio-textarea theater-cue-text"
              rows="2"
              data-cue-input=${idx}
              .value=${live(cue.text)}
              @input=${(ev: Event) => {
                cues[idx] = { ...cues[idx], text: (ev.currentTarget as HTMLTextAreaElement).value };
              }}
            ></textarea>
          </div>`;
        },
      )}`,
      listEl,
    );

    safeLitRender(
      html`
        <button
          type="button"
          class="cinema-btn cinema-btn-secondary"
          data-theater-action="save-subs"
          ?disabled=${busy}
        >${t("videoTheater.saveSubtitles")}</button>
        ${canRedub
          ? html`<button
              type="button"
              class="cinema-btn cinema-btn-primary"
              data-theater-action="redub-subs"
              ?disabled=${busy}
            >${t("videoTheater.redubVideo")}</button>`
          : nothing}
      `,
      actionsEl,
    );
  }

  videoEl?.addEventListener("timeupdate", () => {
    const tNow = videoEl.currentTime;
    overlay.querySelectorAll<HTMLElement>("[data-cue-idx]").forEach((row) => {
      const s = Number(row.dataset.cueStart || "0");
      const e = Number(row.dataset.cueEnd || "0");
      row.classList.toggle("active", tNow >= s && tNow <= e);
    });
  }, { signal });

  async function saveCues(redub: boolean): Promise<void> {
    if (!opts.api?.cinemaVideoSubtitlesSave || !opts.convId || !opts.videoPath || busy || signal.aborted) return;
    const edited = cues.map((cue, idx) => {
      const ta = overlay.querySelector<HTMLTextAreaElement>(`[data-cue-input="${idx}"]`);
      return {
        ...cue,
        text: ta ? ta.value.trim() : cue.text,
      };
    });
    busy = true;
    renderSubtitlesPanel();
    try {
      const resp = await opts.api.cinemaVideoSubtitlesSave({
        conv_id: opts.convId,
        path: opts.videoPath,
        cues: edited,
        redub,
      });
      if (signal.aborted || !overlay.isConnected) return;
      const data = unwrap<{ subtitles?: VideoSubtitlesPayload }>(resp);
      if (data?.subtitles?.cues) {
        cues = data.subtitles.cues;
        canRedub = Boolean(data.subtitles.can_redub);
      } else {
        cues = edited;
      }
      mediaRev += 1;
      const sep = src.includes("?") ? "&" : "?";
      if (videoEl) {
        const curTime = videoEl.currentTime;
        if (redub) {
          videoEl.src = `${src}${sep}v=${mediaRev}`;
          videoEl.currentTime = curTime;
        }
        const track = videoEl.querySelector<HTMLTrackElement>("track");
        if (track && vttUrl) {
          const vSep = vttUrl.includes("?") ? "&" : "?";
          track.src = `${vttUrl}${vSep}v=${mediaRev}`;
        }
      }
      opts.showToast?.(redub ? t("videoTheater.redubDone") : t("videoTheater.subtitlesSaved"), "success");
      opts.onVideoUpdated?.();
    } catch (err) {
      if (signal.aborted) return;
      const msg = err instanceof Error ? err.message : String(err);
      opts.showToast?.(msg, "error");
    } finally {
      if (!signal.aborted) {
        busy = false;
        renderSubtitlesPanel();
      }
    }
  }

  overlay.addEventListener("click", (ev) => {
    const seekBtn = (ev.target as HTMLElement | null)?.closest<HTMLElement>("[data-theater-seek]");
    if (seekBtn && videoEl) {
      ev.preventDefault();
      const tPos = Number(seekBtn.dataset.theaterSeek || "0");
      if (Number.isFinite(tPos)) {
        videoEl.currentTime = tPos;
        void videoEl.play().catch(() => {});
      }
      return;
    }
    const speedBtn = (ev.target as HTMLElement | null)?.closest<HTMLElement>('[data-cinema-action="video-speed"]');
    if (speedBtn) {
      const spd = Number(speedBtn.dataset.speed || "1");
      if (Number.isFinite(spd) && spd > 0) activeSpeed = spd;
    }
    const act = (ev.target as HTMLElement | null)?.closest<HTMLElement>("[data-theater-action]");
    if (!act) return;
    ev.preventDefault();
    if (act.dataset.theaterAction === "save-subs") {
      void saveCues(false);
    } else if (act.dataset.theaterAction === "redub-subs") {
      void saveCues(true);
    }
  }, { signal });

  void (async () => {
    try {
      const resp = await opts.api!.cinemaVideoSubtitles!(opts.convId!, opts.videoPath!);
      if (signal.aborted || !overlay.isConnected) return;
      const data = unwrap<VideoSubtitlesPayload>(resp);
      if (data && Array.isArray(data.cues)) {
        cues = data.cues;
        canRedub = Boolean(data.can_redub);
        if (!vttUrl && data.vtt_path && opts.api?.cinemaFileUrl && opts.convId) {
          vttUrl = opts.api.cinemaFileUrl(opts.convId, data.vtt_path);
        }
      }
    } catch {
      if (signal.aborted) return;
      cues = [];
    }
    renderSubtitlesPanel();
  })();
}
