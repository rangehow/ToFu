/** motion endpoint facade. Owns wire paths and projections; transport/retry policy arrives through explicit ports. */
import type { EndpointPorts, JsonObject } from './contracts';
export function createMotionEndpoints(ports: EndpointPorts) {
  const { request, post, _resolve } = ports;
  const motion = {
    status:    ()                     =>
      request('/api/v4/motion/status', { method: 'GET', onError: 'null' }),
    shotRecipes: ()                   =>
      request('/api/v4/motion/shot-recipes', { method: 'GET', onError: 'null' }),
    audioContract: ()                 =>
      request('/api/v4/motion/audio-contract', { method: 'GET', onError: 'null' }),
    start:     (body: JsonObject)                 => post('/api/v4/motion/videos', body, { timeout: 0 }),
    poll:      (taskId: string, cursor: number)       =>
      request<Response | null>(`/api/v4/motion/videos/poll/${encodeURIComponent(taskId)}`,
              { method: 'GET', query: { cursor }, parse: 'response', onError: 'null' }),
    abort:     (taskId: string)               =>
      post<null>(`/api/v4/motion/videos/abort/${encodeURIComponent(taskId)}`, {}, { onError: 'null', parse: 'none' }),
    scenes:    (taskId: string)               =>
      request(`/api/v4/motion/videos/${encodeURIComponent(taskId)}/scenes`,
              { method: 'GET', onError: 'null' }),
    regenScene: (taskId: string, sceneId: string)     =>
      post(`/api/v4/motion/videos/${encodeURIComponent(taskId)}/scenes/${encodeURIComponent(sceneId)}/regen`,
           {}, { onError: 'null' }),
    // URL builders for <video> src / download anchors (no fetch involved).
    fileUrl:   (taskId: string, part: string)         =>
      _resolve(`/api/v4/motion/videos/${encodeURIComponent(taskId)}/file` +
               (part ? '?part=' + encodeURIComponent(part) : '')),
    sceneFileUrl: (taskId: string, sceneId: string)   =>
      _resolve(`/api/v4/motion/videos/${encodeURIComponent(taskId)}/scenes/${encodeURIComponent(sceneId)}/file`),
    // Interactive Cinema Director endpoints (owner-scoped & workspace-confined).
    cinemaFileUrl: (convId: string, filePath: string) =>
      _resolve(`/api/v4/motion/cinema/file?conv_id=${encodeURIComponent(convId)}&path=${encodeURIComponent(filePath)}`),
    cinemaWorkspace: (convId: string, projectDir?: string) =>
      request('/api/v4/motion/cinema/workspace', {
        method: 'GET',
        query: projectDir ? { conv_id: convId, project_dir: projectDir } : { conv_id: convId },
        onError: 'null',
      }),
    cinemaApproveQuote: (body: JsonObject) =>
      post('/api/v4/motion/cinema/approve-quote', body),
    cinemaSubmitTaste: (body: JsonObject) =>
      post('/api/v4/motion/cinema/taste', body),
    // Live Interactive Slide Deck Studio endpoints (workspace-confined + strict CSP).
    cinemaSlidesManifest: (convId: string, filePath: string) =>
      request('/api/v4/motion/cinema/slides/manifest', {
        method: 'GET',
        query: { conv_id: convId, path: filePath },
        onError: 'null',
      }),
    cinemaSlidesPageHtmlUrl: (convId: string, filePath: string, page: number, rev?: number) =>
      _resolve(
        `/api/v4/motion/cinema/slides/page-html?conv_id=${encodeURIComponent(convId)}`
        + `&path=${encodeURIComponent(filePath)}&page=${encodeURIComponent(String(page))}`
        + (rev ? `&v=${encodeURIComponent(String(rev))}` : ''),
      ),
    cinemaSlidesPatch: (body: JsonObject) =>
      post('/api/v4/motion/cinema/slides/patch', body),
    cinemaSlidesToVideo: (body: JsonObject) =>
      post('/api/v4/motion/cinema/slides/to-video', body, { timeout: 0 }),
    cinemaVideoSubtitles: (convId: string, filePath: string) =>
      request('/api/v4/motion/cinema/video/subtitles', {
        method: 'GET',
        query: { conv_id: convId, path: filePath },
        onError: 'null',
      }),
    cinemaVideoSubtitlesSave: (body: JsonObject) =>
      post('/api/v4/motion/cinema/video/subtitles', body, { timeout: 0 }),
  };
  return motion;
}
