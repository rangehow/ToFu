# Composed Runtime Sections (`frontend/src/runtime/sections/`)

`manifest.json` orders the retained runtime sections composed into `frontend/src/runtime/app-runtime.js` (eager core) and 17 `*.generated.js` lazy bundles. Never hand-edit `app-runtime.js` or `*.generated.js`; edit source sections here and run `npm run generate:runtime && npm run check:runtime`.

## Eager Core Sections (`app-runtime.js`)

| Group | Files | Responsibility |
| --- | --- | --- |
| Core state & helpers | `core.js`, `core/{brand_logo,client_log_relay,conv_apply_settings,conversation_catalog,conversation_invalidation,cost,debug_state,folders,markdown,toast}.js` | Shared conversation store, folder catalog, Markdown renderer, cost accounting, toast notifications |
| Transport & live push | `api.js`, `push.js`, `feature-bridge.js` | Legacy runtime API facade over `frontend/src/api/`, WebSocket push listener (`/ws/push`), lazy feature invocation bridge |
| Conversation & streaming UI | `ui/{conversation_list,finish_info,popups,send_button,stream_lifecycle,streaming_render,streaming_swarm_panel,swarm_live_projection,tool_rounds,tool_rounds_rich,turn_nav,workunit_tracker}.js` | Conversation list projection, SSE streaming loop, tool/swarm cards, send button state, turn navigator |
| Main shell orchestration | `main.js`, `main/{conversation_turn_store,main_conv_lifecycle,main_folders_mobile,main_input_handling,main_send_pipeline,main_toolbar_ui}.js` | Boot orchestration, composer pipeline, mode/effort badges, mobile panels, keyboard shortcut wiring |
| Shell chrome & rails | `context-bar.js`, `background-activity.js`, `presence.js`, `info-rail.js`, `mobile_panels.js`, `project_state.js`, `execution-interactions.js`, `compaction-viewer-state.js`, `diag_collect.js` | Context rail, active presence strip, right info rail, project state sync, execution controls |
| Lazy proxy shims | `artifacts_proxy.js`, `export-images.js`, `translation_proxy.js`, `upload_proxy.js`, `upload_preview.js`, `voice.js` | Lightweight entry stubs that load heavy bundles on first user interaction |

## Lazy Bundles (`*.generated.js`, loaded via `frontend/src/features/*.ts`)

- `settings-presenters` (`settings.js`, `settings/*.js`, `widgets/*.js`)
- `paper-reader-presenters` (`paper/report.js`, `paper-reader.js`) & `paper-media-presenters` (`paper/podcast.js`, `paper/video.js`)
- `orchestration-presenters` (`orchestration*.js` — node graph studio)
- `project-presenters`, `project-brain`, `myday-presenters`, `knowledge-presenters`, `browser-extension-presenters`, `diagnostics-presenters`, `compaction-viewer-presenters`, `utility-panels` (`update.js`, `timer.js`), `artifacts`, `cost-popover`, `translation`, `upload`. (Legacy `image-generation` was retired in favor of typed `frontend/src/features/media-studio/`.)

## Migration Rule

Do not add new UI features inside `runtime/sections/`. Build new interactive UI as typed declarative surfaces under `frontend/src/surfaces/` (loaded lazily via `frontend/src/application.ts` or `frontend/src/features/`).
