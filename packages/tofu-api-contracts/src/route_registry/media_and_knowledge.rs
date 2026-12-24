//! Artifacts, slides, motion video, knowledge studio, search, and media routes.

use super::{route, v4, Access::Require, Owner, RouteRegistration};

const ARTIFACTS_WITH_RESPONSE_SURFACES: Owner =
    owner!("routes/artifacts", "routes/response_surfaces");
const UPLOADS: Owner = owner!("routes/uploads", "routes/media_document_upload");
const ARTIFACTS: Owner = owner!("routes/artifacts");
const AUDIO: Owner = owner!("routes/audio");
const KNOWLEDGE: Owner = owner!(
    "routes/knowledge",
    "routes/knowledge_batch_upload",
    "routes/knowledge_reindex"
);
const MEDIA: Owner = owner!("routes/media", "routes/media_document_upload");
const MEDIA_GENERATIONS: Owner = owner!("routes/media_generations");
const MOTION: Owner = owner!("routes/motion", "routes/motion/cinema_api");
const MOTION_CINEMA_API: Owner = owner!("routes/motion/cinema_api");
const TASKS: Owner = owner!("routes/tasks", "routes/tasks/archive_and_trace");
const SLIDES: Owner = owner!("routes/slides");

pub(super) const ROUTES: &[RouteRegistration] = &[
    route("GET", "/api/artifacts/<artifact_id>/download", Require(&["conversations"]))
        .operation("artifacts_api_download_artifact_get")
        .openapi_path("/api/artifacts/{artifact_id}/download")
        .describe(&["artifacts"], "Download an owned immutable artifact")
        .raw_success()
        .handler(ARTIFACTS_WITH_RESPONSE_SURFACES, "api_download_artifact"),
    route("GET", "/api/artifacts/<artifact_id>/export", Require(&["conversations"]))
        .operation("artifacts_api_export_artifact_get")
        .openapi_path("/api/artifacts/{artifact_id}/export")
        .describe(&["legacy"], "artifacts.api_export_artifact")
        .raw_success()
        .handler(ARTIFACTS_WITH_RESPONSE_SURFACES, "api_export_artifact"),
    route("GET", "/api/artifacts/<artifact_id>/raw", Require(&["conversations"]))
        .operation("artifacts_api_get_artifact_raw_get")
        .openapi_path("/api/artifacts/{artifact_id}/raw")
        .describe(&["legacy"], "artifacts.api_get_artifact_raw")
        .raw_success()
        .handler(ARTIFACTS_WITH_RESPONSE_SURFACES, "api_get_artifact_raw"),
    route("GET", "/api/artifacts/<artifact_id>/view", Require(&["conversations"]))
        .operation("artifacts_api_get_artifact_view_get")
        .openapi_path("/api/artifacts/{artifact_id}/view")
        .describe(&["legacy"], "artifacts.api_get_artifact_view")
        .raw_success()
        .handler(ARTIFACTS_WITH_RESPONSE_SURFACES, "api_get_artifact_view"),
    route("GET", "/api/images/<filename>", Require(&["conversations"]))
        .operation("upload_serve_image_get")
        .openapi_path("/api/images/{filename}")
        .describe(&["legacy"], "upload.serve_image")
        .raw_success()
        .handler(UPLOADS, "serve_image"),
    route("POST", "/api/images/upload", Require(&["conversations"]))
        .operation("upload_upload_image_post")
        .describe(&["legacy"], "upload.upload_image")
        .undocumented()
        .handler(UPLOADS, "upload_image"),
    v4("GET", "/api/v4/artifacts", Require(&["conversations"]))
        .operation("api_v1_artifacts_v4_list_artifacts_v1_2_get")
        .describe(&["artifacts"], "List artifacts")
        .handler(ARTIFACTS, "list_artifacts_v1"),
    v4("DELETE", "/api/v4/artifacts/<artifact_id>", Require(&["conversations"]))
        .operation("api_v1_artifacts_v4_delete_artifact_v1_8_delete")
        .openapi_path("/api/v4/artifacts/{artifact_id}")
        .describe(&["artifacts"], "Soft-delete an artifact")
        .handler(ARTIFACTS, "delete_artifact_v1"),
    v4("GET", "/api/v4/artifacts/<artifact_id>", Require(&["conversations"]))
        .operation("api_v1_artifacts_v4_get_artifact_v1_3_get")
        .openapi_path("/api/v4/artifacts/{artifact_id}")
        .describe(&["artifacts"], "Get artifact metadata")
        .handler(ARTIFACTS, "get_artifact_v1"),
    v4("GET", "/api/v4/artifacts/<artifact_id>/pages", Require(&["conversations"]))
        .operation("api_v1_artifacts_v4_presentation_pages_v1_5_get")
        .openapi_path("/api/v4/artifacts/{artifact_id}/pages")
        .describe(&["artifacts"], "Page count and geometry of a published .pptx attachment")
        .handler(ARTIFACTS, "presentation_pages_v1"),
    v4("GET", "/api/v4/artifacts/<artifact_id>/pages/<int:index>", Require(&["conversations"]))
        .operation("api_v1_artifacts_v4_presentation_page_v1_6_get")
        .openapi_path("/api/v4/artifacts/{artifact_id}/pages/{index}")
        .describe(&["artifacts"], "Render one page of a published .pptx attachment with its link boxes")
        .handler(ARTIFACTS, "presentation_page_v1"),
    v4("POST", "/api/v4/artifacts/<artifact_id>/pin", Require(&["conversations"]))
        .operation("api_v1_artifacts_v4_toggle_pin_v1_7_post")
        .openapi_path("/api/v4/artifacts/{artifact_id}/pin")
        .describe(&["artifacts"], "Set/clear the pin flag")
        .handler(ARTIFACTS, "toggle_pin_v1"),
    v4("GET", "/api/v4/artifacts/<artifact_id>/review", Require(&["chat"]))
        .operation("api_v1_artifacts_v4_read_artifact_review_v1_0_get")
        .openapi_path("/api/v4/artifacts/{artifact_id}/review")
        .describe(&["artifacts"], "Read version-bound artifact owner review")
        .handler(ARTIFACTS, "read_artifact_review_v1"),
    v4("POST", "/api/v4/artifacts/<artifact_id>/review", Require(&["chat"]))
        .operation("api_v1_artifacts_v4_update_artifact_review_v1_1_post")
        .openapi_path("/api/v4/artifacts/{artifact_id}/review")
        .describe(&["artifacts"], "Save requirements or an owner review of one artifact version")
        .handler(ARTIFACTS, "update_artifact_review_v1"),
    v4("GET", "/api/v4/artifacts/<artifact_id>/versions", Require(&["conversations"]))
        .operation("api_v1_artifacts_v4_list_versions_v1_4_get")
        .openapi_path("/api/v4/artifacts/{artifact_id}/versions")
        .describe(&["artifacts"], "Get the version chain for an artifact")
        .handler(ARTIFACTS, "list_versions_v1"),
    v4("POST", "/api/v4/artifacts/scan", Require(&["conversations"]))
        .operation("api_v1_artifacts_v4_scan_conv_v1_9_post")
        .describe(&["artifacts"], "Re-scan a conversation's messages for inline artifacts")
        .handler(ARTIFACTS, "scan_conv_v1"),
    v4("GET", "/api/v4/audio/capabilities", Require(&["chat"]))
        .operation("api_v1_audio_v4_audio_capabilities_v1_0_get")
        .describe(&["audio"], "Voice-input availability")
        .handler(AUDIO, "audio_capabilities_v1"),
    v4("POST", "/api/v4/audio/transcribe", Require(&["chat"]))
        .operation("api_v1_audio_v4_transcribe_audio_v1_1_post")
        .describe(&["audio"], "Transcribe an audio blob to text")
        .handler(AUDIO, "transcribe_audio_v1"),
    v4("POST", "/api/v4/images/generate", Require(&["agents:image"]))
        .operation("api_v1_uploads_v4_generate_image_route_0_post")
        .describe(&["v4"], "api_v1_uploads_v4.generate_image_route_0")
        .undocumented()
        .handler(UPLOADS, "generate_image_route"),
    v4("GET", "/api/v4/images/models", Require(&["agents:image"]))
        .operation("api_v1_uploads_v4_list_image_models_1_get")
        .describe(&["v4"], "api_v1_uploads_v4.list_image_models_1")
        .undocumented()
        .handler(UPLOADS, "list_image_models"),
    v4("GET", "/api/v4/knowledge", Require(&["conversations"]))
        .operation("api_v1_knowledge_v4_knowledge_status_v1_0_get")
        .describe(&["knowledge"], "Local knowledge-base status")
        .handler(KNOWLEDGE, "knowledge_status_v1"),
    v4("GET", "/api/v4/knowledge/activity", Require(&["conversations"]))
        .operation("api_v1_knowledge_v4_knowledge_activity_v1_1_get")
        .describe(&["knowledge"], "Local knowledge background activity")
        .handler(KNOWLEDGE, "knowledge_activity_v1"),
    v4("GET", "/api/v4/knowledge/assets/<asset_id>", Require(&["conversations"]))
        .operation("api_v1_knowledge_v4_knowledge_asset_v1_4_get")
        .openapi_path("/api/v4/knowledge/assets/{asset_id}")
        .describe(&["knowledge"], "Read an authenticated knowledge image asset")
        .raw_success()
        .handler(KNOWLEDGE, "knowledge_asset_v1"),
    v4("POST", "/api/v4/knowledge/documents", Require(&["conversations"]))
        .operation("api_v1_knowledge_v4_knowledge_upload_v1_5_post")
        .describe(&["knowledge"], "Upload and index local knowledge documents")
        .handler(KNOWLEDGE, "knowledge_upload_v1"),
    v4("DELETE", "/api/v4/knowledge/documents/<document_id>", Require(&["conversations"]))
        .operation("api_v1_knowledge_v4_knowledge_delete_v1_8_delete")
        .openapi_path("/api/v4/knowledge/documents/{document_id}")
        .describe(&["knowledge"], "Delete one local knowledge document")
        .handler(KNOWLEDGE, "knowledge_delete_v1"),
    v4("GET", "/api/v4/knowledge/documents/<document_id>/content", Require(&["conversations"]))
        .operation("api_v1_knowledge_v4_knowledge_content_v1_6_get")
        .openapi_path("/api/v4/knowledge/documents/{document_id}/content")
        .describe(&["knowledge"], "Inspect parsed local knowledge content")
        .handler(KNOWLEDGE, "knowledge_content_v1"),
    v4("POST", "/api/v4/knowledge/documents/<document_id>/reindex", Require(&["conversations"]))
        .operation("api_v1_knowledge_v4_knowledge_reindex_v1_7_post")
        .openapi_path("/api/v4/knowledge/documents/{document_id}/reindex")
        .describe(&["knowledge"], "Re-parse and reindex one local document")
        .handler(KNOWLEDGE, "knowledge_reindex_v1"),
    v4("POST", "/api/v4/knowledge/search", Require(&["conversations"]))
        .operation("api_v1_knowledge_v4_knowledge_search_v1_3_post")
        .describe(&["knowledge"], "Preview the local knowledge index")
        .handler(KNOWLEDGE, "knowledge_search_v1"),
    v4("POST", "/api/v4/knowledge/settings", Require(&["conversations"]))
        .operation("api_v1_knowledge_v4_knowledge_settings_v1_2_post")
        .describe(&["knowledge"], "Enable or disable local knowledge retrieval")
        .handler(KNOWLEDGE, "knowledge_settings_v1"),
    v4("POST", "/api/v4/media/attachments", Require(&["conversations"]))
        .operation("api_v1_media_v4_upload_media_attachment_v1_0_post")
        .describe(&["media"], "Upload and index one chat document attachment")
        .handler(MEDIA, "upload_media_attachment_v1"),
    v4("DELETE", "/api/v4/media/attachments/<attachment_id>", Require(&["conversations"]))
        .operation("api_v1_media_v4_delete_media_attachment_v1_4_delete")
        .openapi_path("/api/v4/media/attachments/{attachment_id}")
        .describe(&["media"], "Delete an attachment original and derived evidence")
        .handler(MEDIA, "delete_media_attachment_v1"),
    v4("GET", "/api/v4/media/attachments/<attachment_id>", Require(&["conversations"]))
        .operation("api_v1_media_v4_media_attachment_v1_2_get")
        .openapi_path("/api/v4/media/attachments/{attachment_id}")
        .describe(&["media"], "Read canonical chat attachment metadata")
        .handler(MEDIA, "media_attachment_v1"),
    v4("GET", "/api/v4/media/attachments/<attachment_id>/source", Require(&["conversations"]))
        .operation("api_v1_media_v4_media_attachment_source_v1_3_get")
        .openapi_path("/api/v4/media/attachments/{attachment_id}/source")
        .describe(&["media"], "Stream an attachment original")
        .raw_success()
        .handler(MEDIA, "media_attachment_source_v1"),
    v4("POST", "/api/v4/media/attachments/archive", Require(&["conversations"]))
        .operation("api_v1_media_v4_store_archive_attachment_v1_1_post")
        .describe(&["media"], "Store a dropped chat archive verbatim in a managed workspace")
        .handler(MEDIA, "store_archive_attachment_v1"),
    v4("GET", "/api/v4/media/capabilities", Require(&["tasks"]))
        .operation("api_v1_media_v4_media_capabilities_v1_get")
        .describe(&["media"], "List owner-scoped multimodal generation capabilities unlocked by bound subscriptions and credentials")
        .handler(MEDIA_GENERATIONS, "media_capabilities_v1"),
    v4("GET", "/api/v4/media/generations", Require(&["tasks"]))
        .operation("api_v1_media_v4_list_media_generations_v1_get")
        .describe(&["media"], "List owner-scoped multimodal generation jobs and persisted assets")
        .handler(MEDIA_GENERATIONS, "list_media_generations_v1"),
    v4("POST", "/api/v4/media/generations", Require(&["tasks"]))
        .operation("api_v1_media_v4_create_media_generation_v1_post")
        .describe(&["media"], "Create a unified multimodal generation job (image, video, music, or speech)")
        .handler(MEDIA_GENERATIONS, "create_media_generation_v1"),
    v4("GET", "/api/v4/media/generations/<generation_id>", Require(&["tasks"]))
        .operation("api_v1_media_v4_get_media_generation_v1_get")
        .openapi_path("/api/v4/media/generations/{generation_id}")
        .describe(&["media"], "Get a persisted multimodal generation job and its assets")
        .handler(MEDIA_GENERATIONS, "get_media_generation_v1"),
    v4("POST", "/api/v4/media/generations/<generation_id>/cancel", Require(&["tasks"]))
        .operation("api_v1_media_v4_cancel_media_generation_v1_post")
        .openapi_path("/api/v4/media/generations/{generation_id}/cancel")
        .describe(&["media"], "Cancel an active multimodal generation job")
        .handler(MEDIA_GENERATIONS, "cancel_media_generation_v1"),
    v4("GET", "/api/v4/media/assets/<asset_id>", Require(&["tasks"]))
        .operation("api_v1_media_v4_get_media_asset_v1_get")
        .openapi_path("/api/v4/media/assets/{asset_id}")
        .describe(&["media"], "Stream or download an owner-scoped generated media asset")
        .raw_success()
        .handler(MEDIA_GENERATIONS, "get_media_asset_v1"),
    v4("GET", "/api/v4/motion/audio-contract", Require(&["tasks"]))
        .operation("api_v1_motion_v4_motion_audio_contract_2_get")
        .describe(&["motion"], "Get the motion audio-plan contract and example")
        .handler(MOTION, "motion_audio_contract"),
    v4("POST", "/api/v4/motion/cinema/approve-quote", Require(&["tasks"]))
        .operation("api_v1_motion_v4_cinema_approve_quote_post")
        .describe(&["motion"], "Sign and persist owner approval for a Cinema Director cost quote")
        .handler(MOTION_CINEMA_API, "cinema_approve_quote"),
    v4("GET", "/api/v4/motion/cinema/file", Require(&["tasks"]))
        .operation("api_v1_motion_v4_cinema_file_get")
        .describe(&["motion"], "Serve an owner-confined deliverable artifact (image, video, audio, PPTX, PDF)")
        .raw_success()
        .handler(MOTION_CINEMA_API, "cinema_file"),
    v4("GET", "/api/v4/motion/cinema/slides/manifest", Require(&["tasks"]))
        .operation("api_v1_motion_v4_cinema_slides_manifest_get")
        .describe(&["motion"], "Inspect an editable workspace PPTX deck manifest, elements, notes, and theme presets")
        .handler(MOTION_CINEMA_API, "cinema_slides_manifest"),
    route("GET", "/api/v4/motion/cinema/slides/page-html", Require(&["tasks"]))
        .operation("api_v1_motion_v4_cinema_slides_page_html_get")
        .describe(&["motion"], "Render a single workspace PPTX slide page to sandboxed HTML+SVG preview")
        .raw_success()
        .handler(MOTION_CINEMA_API, "cinema_slides_page_html"),
    v4("POST", "/api/v4/motion/cinema/slides/patch", Require(&["tasks"]))
        .operation("api_v1_motion_v4_cinema_slides_patch_post")
        .describe(&["motion"], "Apply live edits or zero-LLM theme restyling to a workspace PPTX deck and re-export")
        .handler(MOTION_CINEMA_API, "cinema_slides_patch"),
    v4("POST", "/api/v4/motion/cinema/slides/to-video", Require(&["tasks"]))
        .operation("api_v1_motion_v4_cinema_slides_to_video_post")
        .describe(&["motion"], "Deterministically render an editable PPTX deck into a narrated MP4 with subtitles and ducked BGM")
        .handler(MOTION_CINEMA_API, "cinema_slides_to_video"),
    v4("GET", "/api/v4/motion/cinema/video/subtitles", Require(&["tasks"]))
        .operation("api_v1_motion_v4_cinema_video_subtitles_get")
        .describe(&["motion"], "Inspect structured subtitle cues and narrated-deck segment metadata for a workspace video")
        .handler(MOTION_CINEMA_API, "cinema_video_subtitles_get"),
    v4("POST", "/api/v4/motion/cinema/video/subtitles", Require(&["tasks"]))
        .operation("api_v1_motion_v4_cinema_video_subtitles_post")
        .describe(&["motion"], "Update video subtitle cues and optionally re-dub changed segments with cached slide reuse")
        .handler(MOTION_CINEMA_API, "cinema_video_subtitles_post"),
    v4("POST", "/api/v4/motion/cinema/taste", Require(&["tasks"]))
        .operation("api_v1_motion_v4_cinema_taste_post")
        .describe(&["motion"], "Persist Cinema Director candidate ratings and compute taste summary")
        .handler(MOTION_CINEMA_API, "cinema_taste"),
    v4("GET", "/api/v4/motion/cinema/workspace", Require(&["tasks"]))
        .operation("api_v1_motion_v4_cinema_workspace_get")
        .describe(&["motion"], "Inspect Cinema Director workspace state, stages, spend and artifacts")
        .handler(MOTION_CINEMA_API, "cinema_workspace"),
    v4("GET", "/api/v4/motion/shot-recipes", Require(&["tasks"]))
        .operation("api_v1_motion_v4_motion_shot_recipes_1_get")
        .describe(&["motion"], "List structured motion-video shot recipes")
        .handler(MOTION, "motion_shot_recipes"),
    v4("GET", "/api/v4/motion/status", Require(&["tasks"]))
        .operation("api_v1_motion_v4_motion_status_0_get")
        .describe(&["motion"], "Motion-video environment probe")
        .handler(MOTION, "motion_status"),
    v4("POST", "/api/v4/motion/videos", Require(&["tasks"]))
        .operation("api_v1_motion_v4_start_motion_task_3_post")
        .describe(&["motion"], "Start (or join) a motion-video task")
        .handler(MOTION, "start_motion_task"),
    v4("GET", "/api/v4/motion/videos/<task_id>/file", Require(&["tasks"]))
        .operation("api_v1_motion_v4_serve_motion_file_6_get")
        .openapi_path("/api/v4/motion/videos/{task_id}/file")
        .describe(&["v4"], "api_v1_motion_v4.serve_motion_file_6")
        .raw_success()
        .handler(MOTION, "serve_motion_file"),
    v4("GET", "/api/v4/motion/videos/<task_id>/scenes", Require(&["tasks"]))
        .operation("api_v1_motion_v4_list_motion_scenes_7_get")
        .openapi_path("/api/v4/motion/videos/{task_id}/scenes")
        .describe(&["motion"], "List a video job's scenes")
        .handler(MOTION, "list_motion_scenes"),
    v4("POST", "/api/v4/motion/videos/<task_id>/scenes/<scene_id>/edit", Require(&["tasks"]))
        .operation("api_v1_motion_v4_edit_scene_10_post")
        .openapi_path("/api/v4/motion/videos/{task_id}/scenes/{scene_id}/edit")
        .describe(&["motion"], "Rewrite one scene from a user instruction and re-assemble")
        .handler(MOTION, "edit_scene"),
    v4("GET", "/api/v4/motion/videos/<task_id>/scenes/<scene_id>/file", Require(&["tasks"]))
        .operation("api_v1_motion_v4_serve_scene_file_8_get")
        .openapi_path("/api/v4/motion/videos/{task_id}/scenes/{scene_id}/file")
        .describe(&["v4"], "api_v1_motion_v4.serve_scene_file_8")
        .raw_success()
        .handler(MOTION, "serve_scene_file"),
    v4("POST", "/api/v4/motion/videos/<task_id>/scenes/<scene_id>/regen", Require(&["tasks"]))
        .operation("api_v1_motion_v4_regen_scene_9_post")
        .openapi_path("/api/v4/motion/videos/{task_id}/scenes/{scene_id}/regen")
        .describe(&["motion"], "Re-render one scene and re-assemble the final video")
        .handler(MOTION, "regen_scene"),
    v4("POST", "/api/v4/motion/videos/<task_id>/scenes/<scene_id>/revert", Require(&["tasks"]))
        .operation("api_v1_motion_v4_revert_scene_11_post")
        .openapi_path("/api/v4/motion/videos/{task_id}/scenes/{scene_id}/revert")
        .describe(&["motion"], "Restore one scene to a composition snapshot version")
        .handler(MOTION, "revert_scene"),
    v4("POST", "/api/v4/motion/videos/<task_id>/subtitle-style", Require(&["tasks"]))
        .operation("api_v1_motion_v4_set_subtitle_style_route_12_post")
        .openapi_path("/api/v4/motion/videos/{task_id}/subtitle-style")
        .describe(&["motion"], "Pin a subtitle style and re-burn/re-mux the video")
        .handler(MOTION, "set_subtitle_style_route"),
    v4("POST", "/api/v4/motion/videos/abort/<task_id>", Require(&["tasks"]))
        .operation("api_v1_motion_v4__abort_5_post")
        .openapi_path("/api/v4/motion/videos/abort/{task_id}")
        .describe(&["tasks"], "Abort motion-video task")
        .handler(TASKS, "register_task_routes.<locals>._abort"),
    v4("GET", "/api/v4/motion/videos/poll/<task_id>", Require(&["tasks"]))
        .operation("api_v1_motion_v4__poll_4_get")
        .openapi_path("/api/v4/motion/videos/poll/{task_id}")
        .describe(&["tasks"], "Poll motion-video task events")
        .handler(TASKS, "register_task_routes.<locals>._poll"),
    v4("GET", "/api/v4/slides/<task_id>/file", Require(&["conversations"]))
        .operation("api_v1_slides_v4_serve_deck_file_0_get")
        .openapi_path("/api/v4/slides/{task_id}/file")
        .describe(&["v4"], "api_v1_slides_v4.serve_deck_file_0")
        .raw_success()
        .handler(SLIDES, "serve_deck_file"),
    v4("GET", "/api/v4/slides/<task_id>/pages/<int:n>.html", Require(&["conversations"]))
        .operation("api_v1_slides_v4_serve_page_html_2_get")
        .openapi_path("/api/v4/slides/{task_id}/pages/{n}.html")
        .describe(&["v4"], "api_v1_slides_v4.serve_page_html_2")
        .undocumented()
        .handler(SLIDES, "serve_page_html"),
    v4("GET", "/api/v4/slides/<task_id>/pages/<int:n>.png", Require(&["conversations"]))
        .operation("api_v1_slides_v4_serve_page_preview_1_get")
        .openapi_path("/api/v4/slides/{task_id}/pages/{n}.png")
        .describe(&["v4"], "api_v1_slides_v4.serve_page_preview_1")
        .raw_success()
        .handler(SLIDES, "serve_page_preview"),
    v4("GET", "/api/v4/slides/<task_id>/pages/<int:n>/elements", Require(&["conversations"]))
        .operation("api_v1_slides_v4_list_page_elements_3_get")
        .openapi_path("/api/v4/slides/{task_id}/pages/{n}/elements")
        .describe(&["v4"], "api_v1_slides_v4.list_page_elements_3")
        .undocumented()
        .handler(SLIDES, "list_page_elements"),
    v4("POST", "/api/v4/slides/<task_id>/pages/<int:n>/patch", Require(&["conversations"]))
        .operation("api_v1_slides_v4_patch_page_route_4_post")
        .openapi_path("/api/v4/slides/{task_id}/pages/{n}/patch")
        .describe(&["v4"], "api_v1_slides_v4.patch_page_route_4")
        .undocumented()
        .handler(SLIDES, "patch_page_route"),
    v4("POST", "/api/v4/slides/import-template", Require(&["conversations"]))
        .operation("api_v1_slides_v4_import_template_route_5_post")
        .describe(&["v4"], "api_v1_slides_v4.import_template_route_5")
        .undocumented()
        .handler(SLIDES, "import_template_route"),
    v4("GET", "/api/v4/slides/manifest", Require(&["conversations"]))
        .operation("api_v1_slides_v4_manifest_get")
        .describe(&["slides"], "Inspect an editable workspace PPTX deck manifest, elements, notes, and theme presets")
        .handler(SLIDES, "slides_manifest"),
    route("GET", "/api/v4/slides/page-html", Require(&["conversations"]))
        .operation("api_v1_slides_v4_page_html_get")
        .describe(&["slides"], "Render a single workspace PPTX slide page to sandboxed HTML+SVG preview")
        .raw_success()
        .handler(SLIDES, "slides_page_html"),
    v4("POST", "/api/v4/slides/patch", Require(&["conversations"]))
        .operation("api_v1_slides_v4_patch_post")
        .describe(&["slides"], "Apply live edits or zero-LLM theme restyling to a workspace PPTX deck and re-export")
        .handler(SLIDES, "slides_patch"),
    v4("POST", "/api/v4/slides/to-video", Require(&["conversations"]))
        .operation("api_v1_slides_v4_to_video_post")
        .describe(&["slides"], "Deterministically render an editable PPTX deck into a narrated MP4 with subtitles and ducked BGM")
        .handler(SLIDES, "slides_to_video"),
];
