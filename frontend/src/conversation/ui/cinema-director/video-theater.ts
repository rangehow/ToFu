/** Fullscreen Media Lightbox & Interactive Video Theater with synced segment
 * subtitle proofreading and incremental single-segment re-dubbing.
 */
import { escapeHtml } from "../../../html-safety";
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

function fmtTime(sec: number): string {
  const s = Math.max(0, Math.floor(sec));
  const m = Math.floor(s / 60);
  const rem = s % 60;
  return `${String(m).padStart(2, "0")}:${String(rem).padStart(2, "0")}`;
}

export function closeMediaLightbox(doc: Document): void {
  const lb = doc.getElementById(LIGHTBOX_ID);
  if (lb) lb.remove();
}

export function openMediaLightbox(opts: LightboxOptions): void {
  const { doc, src, caption } = opts;
  if (!src) return;
  closeMediaLightbox(doc);
  const isVideo = opts.kind === "video";
  let vttUrl = opts.vttUrl || "";
  let mediaRev = 1;
  let cues: VideoSubtitleCue[] = [];
  let canRedub = false;
  let busy = false;

  const overlay = doc.createElement("div");
  overlay.id = LIGHTBOX_ID;
  overlay.className = `cinema-lightbox${isVideo ? " cinema-lightbox-theater" : ""}`;
  overlay.setAttribute("role", "dialog");
  overlay.setAttribute("aria-modal", "true");
  overlay.setAttribute("aria-label", caption || "Media Preview");

  const speedBar = isVideo
    ? `<div class="cinema-speed-group" role="group" aria-label="Playback speed">`
      + [0.75, 1, 1.25, 1.5]
        .map(
          (spd) =>
            `<button type="button" class="cinema-tag-chip${spd === 1 ? " active" : ""}" data-cinema-action="video-speed" data-speed="${spd}">${spd}×</button>`,
        )
        .join("")
      + `</div>`
    : "";

  const canInspectSubs = Boolean(isVideo && opts.api?.cinemaVideoSubtitles && opts.convId && opts.videoPath);
  const bodyHtml = isVideo
    ? `<div class="cinema-theater-stage">`
      + `<video class="cinema-lightbox-video" data-theater-video src="${escapeHtml(src)}" controls autoplay playsinline crossorigin="use-credentials">`
      + (vttUrl ? `<track kind="subtitles" srclang="zh" label="${escapeHtml(t("videoTheater.downloadVtt"))}" src="${escapeHtml(vttUrl)}" default />` : "")
      + `</video></div>`
      + (canInspectSubs
        ? `<aside class="cinema-theater-subs" data-theater-subs>`
          + `<div class="cinema-theater-subs-head"><strong>${escapeHtml(t("videoTheater.subtitlesTitle"))}</strong></div>`
          + `<div class="cinema-theater-subs-list" data-theater-subs-list></div>`
          + `<div class="cinema-theater-subs-actions" data-theater-subs-actions></div>`
          + `</aside>`
        : "")
    : `<img class="cinema-lightbox-img" src="${escapeHtml(src)}" alt="${escapeHtml(caption)}" />`;

  overlay.innerHTML =
    `<div class="cinema-lightbox-backdrop" data-cinema-action="close-lightbox"></div>`
    + `<div class="cinema-lightbox-sheet">`
    + `<div class="cinema-lightbox-header">`
    + `<span class="cinema-lightbox-caption">${escapeHtml(caption || "Preview")}</span>`
    + `<div class="cinema-lightbox-tools">`
    + speedBar
    + (isVideo && vttUrl
      ? `<a class="cinema-btn cinema-btn-secondary" data-theater-vtt-dl href="${escapeHtml(vttUrl)}" download>${escapeHtml(t("videoTheater.downloadVtt"))}</a>`
      : "")
    + `<a class="cinema-btn cinema-btn-secondary" href="${escapeHtml(src)}" download>${escapeHtml(isVideo ? t("videoTheater.downloadVideo") : t("videoTheater.downloadImage"))}</a>`
    + `<button type="button" class="cinema-btn cinema-btn-secondary" data-cinema-action="close-lightbox">${escapeHtml(t("slideStudio.close"))}</button>`
    + `</div></div>`
    + `<div class="cinema-lightbox-body${canInspectSubs ? " cinema-theater-split" : ""}">${bodyHtml}</div>`
    + `</div>`;
  doc.body.appendChild(overlay);

  if (!canInspectSubs) return;

  const videoEl = overlay.querySelector<HTMLVideoElement>("[data-theater-video]");
  const listEl = overlay.querySelector<HTMLElement>("[data-theater-subs-list]");
  const actionsEl = overlay.querySelector<HTMLElement>("[data-theater-subs-actions]");

  function renderSubtitlesPanel(): void {
    if (!listEl || !actionsEl) return;
    if (!cues.length) {
      listEl.innerHTML = `<div class="cinema-drawer-empty">${escapeHtml(t("videoTheater.noSubtitles"))}</div>`;
      actionsEl.innerHTML = "";
      return;
    }
    listEl.innerHTML = cues
      .map((cue, idx) => {
        const badge = cue.page ? `#${cue.page}` : `${idx + 1}`;
        const spk = cue.speaker ? ` · ${cue.speaker}` : "";
        return `<div class="theater-cue-item" data-cue-idx="${idx}" data-cue-start="${cue.start_s}" data-cue-end="${cue.end_s}">`
          + `<div class="theater-cue-meta">`
          + `<button type="button" class="theater-cue-seek" data-theater-seek="${cue.start_s}">▶ ${escapeHtml(fmtTime(cue.start_s))}–${escapeHtml(fmtTime(cue.end_s))}</button>`
          + `<span class="slides-meta-pill">${escapeHtml(`${badge}${spk}`)}</span>`
          + `</div>`
          + `<textarea class="slide-studio-textarea theater-cue-text" rows="2" data-cue-input="${idx}">${escapeHtml(cue.text)}</textarea>`
          + `</div>`;
      })
      .join("");

    actionsEl.innerHTML =
      `<button type="button" class="cinema-btn cinema-btn-secondary" data-theater-action="save-subs"${busy ? " disabled" : ""}>${escapeHtml(t("videoTheater.saveSubtitles"))}</button>`
      + (canRedub
        ? `<button type="button" class="cinema-btn cinema-btn-primary" data-theater-action="redub-subs"${busy ? " disabled" : ""}>${escapeHtml(t("videoTheater.redubVideo"))}</button>`
        : "");
  }

  videoEl?.addEventListener("timeupdate", () => {
    const tNow = videoEl.currentTime;
    overlay.querySelectorAll<HTMLElement>("[data-cue-idx]").forEach((row) => {
      const s = Number(row.dataset.cueStart || "0");
      const e = Number(row.dataset.cueEnd || "0");
      row.classList.toggle("active", tNow >= s && tNow <= e);
    });
  });

  async function saveCues(redub: boolean): Promise<void> {
    if (!opts.api?.cinemaVideoSubtitlesSave || !opts.convId || !opts.videoPath || busy) return;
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
      const msg = err instanceof Error ? err.message : String(err);
      opts.showToast?.(msg, "error");
    } finally {
      busy = false;
      renderSubtitlesPanel();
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
    const act = (ev.target as HTMLElement | null)?.closest<HTMLElement>("[data-theater-action]");
    if (!act) return;
    ev.preventDefault();
    if (act.dataset.theaterAction === "save-subs") {
      void saveCues(false);
    } else if (act.dataset.theaterAction === "redub-subs") {
      void saveCues(true);
    }
  });

  void (async () => {
    try {
      const resp = await opts.api!.cinemaVideoSubtitles!(opts.convId!, opts.videoPath!);
      const data = unwrap<VideoSubtitlesPayload>(resp);
      if (data && Array.isArray(data.cues)) {
        cues = data.cues;
        canRedub = Boolean(data.can_redub);
        if (!vttUrl && data.vtt_path && opts.api?.cinemaFileUrl && opts.convId) {
          vttUrl = opts.api.cinemaFileUrl(opts.convId, data.vtt_path);
        }
      }
    } catch {
      cues = [];
    }
    renderSubtitlesPanel();
  })();
}
