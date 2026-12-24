//! Academic paper builds, research foundry, translation, and Overleaf routes.

use super::{route, v4, Access::Require, Owner, RouteRegistration};

const PAPER_DOCUMENTS: Owner = owner!("routes/paper/documents", "routes/paper_pipeline");
const PAPER_NOTES_REVIEW: Owner = owner!("routes/paper/notes_review");
const PAPER_DOCUMENTS_OPEN: Owner = owner!("routes/paper/documents_open", "routes/paper/synctex");
const PAPER_FOLDERS_LIBRARY: Owner = owner!("routes/paper/folders_library");
const TRANSLATE_WITH_AGENTS_EXT: Owner = owner!("routes/translate", "routes/translate_agents_ext");
const PAPER_BUILDS: Owner = owner!("routes/paper/builds", "routes/paper_builds_ext");
const TASKS: Owner = owner!("routes/tasks", "routes/tasks/archive_and_trace");
const PAPER_PIPELINE_PODCAST: Owner = owner!("routes/paper_pipeline/podcast");
const PAPER_PROJECT_OVERVIEW: Owner = owner!("routes/paper/project_overview", "routes/paper");
const PAPER_SUBMISSION_LEDGER: Owner = owner!("routes/paper/submission_ledger", "routes/paper");
const PAPER_CAMPAIGNS: Owner = owner!("routes/paper/campaigns", "routes/paper");
const TRANSLATE_WITH_PAPER_NOTES_REVIEW: Owner =
    owner!("routes/translate", "routes/paper/notes_review");
const RESEARCH: Owner = owner!("routes/research", "routes/research/workspace_read");
const PAPER_PIPELINE: Owner = owner!("routes/paper_pipeline", "routes/paper_builds_ext");
const TRANSLATE_WITH_PAPER_SYNCTEX: Owner = owner!("routes/translate", "routes/paper/synctex");

pub(super) const ROUTES: &[RouteRegistration] = &[
    route("POST", "/api/paper/fetch-arxiv-stream", Require(&["agents:paper"]))
        .operation("paper_fetch_arxiv_stream_post")
        .describe(&["legacy"], "paper.fetch_arxiv_stream")
        .handler(PAPER_DOCUMENTS, "fetch_arxiv_stream"),
    route("GET", "/api/paper/images/<phash>/<filename>", Require(&["agents:paper"]))
        .operation("paper_serve_paper_image_get")
        .openapi_path("/api/paper/images/{phash}/{filename}")
        .describe(&["legacy"], "paper.serve_paper_image")
        .raw_success()
        .handler(PAPER_NOTES_REVIEW, "serve_paper_image"),
    route("GET", "/api/paper/pdf/<filename>", Require(&["agents:paper"]))
        .operation("paper_serve_paper_pdf_get")
        .openapi_path("/api/paper/pdf/{filename}")
        .describe(&["legacy"], "paper.serve_paper_pdf")
        .raw_success()
        .handler(PAPER_DOCUMENTS_OPEN, "serve_paper_pdf"),
    route("POST", "/api/paper/upload", Require(&["agents:paper"]))
        .operation("paper_upload_paper_post")
        .describe(&["legacy"], "paper.upload_paper")
        .undocumented()
        .handler(PAPER_FOLDERS_LIBRARY, "upload_paper"),
    route("POST", "/api/translate/pptx", Require(&["agents:translate"]))
        .operation("translate_translate_pptx_upload_post")
        .describe(&["legacy"], "translate.translate_pptx_upload")
        .undocumented()
        .handler(TRANSLATE_WITH_AGENTS_EXT, "translate_pptx_upload"),
    route("GET", "/api/translate/pptx/download/<filename>", Require(&["agents:translate"]))
        .operation("translate_translate_pptx_download_get")
        .openapi_path("/api/translate/pptx/download/{filename}")
        .describe(&["legacy"], "translate.translate_pptx_download")
        .raw_success()
        .handler(TRANSLATE_WITH_AGENTS_EXT, "translate_pptx_download"),
    v4("POST", "/api/v4/paper/builds", Require(&["tasks"]))
        .operation("api_v1_paper_builds_v4_start_paper_build_13_post")
        .describe(&["paper"], "Start or join an owned paper preview build")
        .handler(PAPER_BUILDS, "start_paper_build"),
    v4("GET", "/api/v4/paper/builds/<document_id>/<build_id>/artifacts/<name>", Require(&["tasks"]))
        .operation("api_v1_paper_builds_v4_read_paper_build_artifact_20_get")
        .openapi_path("/api/v4/paper/builds/{document_id}/{build_id}/artifacts/{name}")
        .describe(&["v4"], "api_v1_paper_builds_v4.read_paper_build_artifact_20")
        .scope(Some(""))
        .raw_success()
        .handler(PAPER_BUILDS, "read_paper_build_artifact"),
    v4("POST", "/api/v4/paper/builds/<document_id>/<build_id>/layout", Require(&["tasks"]))
        .operation("api_v1_paper_builds_v4_paper_build_layout_19_post")
        .openapi_path("/api/v4/paper/builds/{document_id}/{build_id}/layout")
        .describe(&["paper"], "Page map, section map and last-page fullness from one verified build")
        .handler(PAPER_BUILDS, "paper_build_layout"),
    v4("POST", "/api/v4/paper/builds/<document_id>/<build_id>/location", Require(&["tasks"]))
        .operation("api_v1_paper_builds_v4_locate_paper_build_17_post")
        .openapi_path("/api/v4/paper/builds/{document_id}/{build_id}/location")
        .describe(&["paper"], "Locate a source line in an existing paper build")
        .handler(PAPER_BUILDS, "locate_paper_build"),
    v4("POST", "/api/v4/paper/builds/<document_id>/<build_id>/location/inverse", Require(&["tasks"]))
        .operation("api_v1_paper_builds_v4_locate_paper_build_inverse_18_post")
        .openapi_path("/api/v4/paper/builds/{document_id}/{build_id}/location/inverse")
        .describe(&["paper"], "Map a PDF point back to a paper source line (inverse SyncTeX)")
        .handler(PAPER_BUILDS, "locate_paper_build_inverse"),
    v4("POST", "/api/v4/paper/builds/<document_id>/<build_id>/viewers", Require(&["tasks"]))
        .operation("api_v1_paper_builds_v4_update_paper_build_viewer_16_post")
        .openapi_path("/api/v4/paper/builds/{document_id}/{build_id}/viewers")
        .describe(&["paper"], "Retain, renew or release an owned PDF reader reservation")
        .handler(PAPER_BUILDS, "update_paper_build_viewer"),
    v4("GET", "/api/v4/paper/builds/tasks/<task_id>", Require(&["tasks"]))
        .operation("api_v1_paper_builds_v4_paper_task_status_16_get")
        .openapi_path("/api/v4/paper/builds/tasks/{task_id}")
        .describe(&["paper"], "Read one paper preview build task")
        .handler(PAPER_BUILDS, "paper_task_status"),
    v4("POST", "/api/v4/paper/builds/tasks/<task_id>/detach", Require(&["tasks"]))
        .operation("api_v1_paper_builds_v4_detach_paper_build_14_post")
        .openapi_path("/api/v4/paper/builds/tasks/{task_id}/detach")
        .describe(&["paper"], "Detach one paper preview subscriber")
        .handler(PAPER_BUILDS, "detach_paper_build"),
    v4("POST", "/api/v4/paper/builds/tasks/<task_id>/renew", Require(&["tasks"]))
        .operation("api_v1_paper_builds_v4_renew_paper_build_15_post")
        .openapi_path("/api/v4/paper/builds/tasks/{task_id}/renew")
        .describe(&["paper"], "Renew an active paper preview subscription")
        .handler(PAPER_BUILDS, "renew_paper_build"),
    v4("POST", "/api/v4/paper/deepen/abort/<task_id>", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4__abort_30_post")
        .openapi_path("/api/v4/paper/deepen/abort/{task_id}")
        .describe(&["tasks"], "Abort paper-deepen task")
        .handler(TASKS, "register_task_routes.<locals>._abort"),
    v4("GET", "/api/v4/paper/deepen/poll/<task_id>", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4__poll_29_get")
        .openapi_path("/api/v4/paper/deepen/poll/{task_id}")
        .describe(&["tasks"], "Poll paper-deepen task events")
        .handler(TASKS, "register_task_routes.<locals>._poll"),
    v4("POST", "/api/v4/paper/deepen/start", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_start_deepen_task_9_post")
        .describe(&["v4"], "api_v1_paper_v4.start_deepen_task_9")
        .undocumented()
        .handler(PAPER_NOTES_REVIEW, "start_deepen_task"),
    v4("POST", "/api/v4/paper/documents/<document_id>/reading", Require(&["tasks"]))
        .operation("api_v1_paper_builds_v4_save_paper_reading_6_post")
        .openapi_path("/api/v4/paper/documents/{document_id}/reading")
        .describe(&["paper"], "Save owned manuscript reading state with a revision fence")
        .handler(PAPER_BUILDS, "save_paper_reading"),
    v4("POST", "/api/v4/paper/documents/arxiv/import", Require(&["tasks"]))
        .operation("api_v1_paper_builds_v4_import_arxiv_paper_source_12_post")
        .describe(&["paper"], "Import an arXiv e-print source archive into an owned conversation root")
        .handler(PAPER_BUILDS, "import_arxiv_paper_source"),
    v4("POST", "/api/v4/paper/documents/discover", Require(&["tasks"]))
        .operation("api_v1_paper_builds_v4_discover_paper_documents_2_post")
        .describe(&["paper"], "Discover owned TeX documents without compiling")
        .handler(PAPER_BUILDS, "discover_paper_documents"),
    v4("POST", "/api/v4/paper/documents/open", Require(&["tasks"]))
        .operation("api_v1_paper_builds_v4_open_paper_document_4_post")
        .describe(&["paper"], "Open an owned retained manuscript without compiling")
        .handler(PAPER_BUILDS, "open_paper_document"),
    v4("POST", "/api/v4/paper/documents/overleaf/remove", Require(&["tasks"]))
        .operation("api_v1_paper_builds_v4_remove_overleaf_source_1_post")
        .describe(&["paper"], "Remove an owned Overleaf project binding")
        .handler(PAPER_BUILDS, "remove_overleaf_source"),
    v4("POST", "/api/v4/paper/documents/overleaf/select", Require(&["tasks"]))
        .operation("api_v1_paper_builds_v4_select_overleaf_source_0_post")
        .describe(&["paper"], "Bind an Overleaf project and exact export capabilities to an owned conversation")
        .handler(PAPER_BUILDS, "select_overleaf_source"),
    v4("POST", "/api/v4/paper/documents/research/open", Require(&["tasks"]))
        .operation("api_v1_paper_builds_v4_open_research_paper_reading_5_post")
        .describe(&["paper"], "Open owned Research manuscript reading metadata without compiling")
        .handler(PAPER_BUILDS, "open_research_paper_reading"),
    v4("POST", "/api/v4/paper/documents/select", Require(&["tasks"]))
        .operation("api_v1_paper_builds_v4_select_paper_document_3_post")
        .describe(&["paper"], "Persist an owned paper document selection")
        .handler(PAPER_BUILDS, "select_paper_document"),
    v4("POST", "/api/v4/paper/documents/source", Require(&["tasks"]))
        .operation("api_v1_paper_builds_v4_read_paper_document_source_7_post")
        .describe(&["paper"], "Read one owned paper source file for the read-only code view")
        .handler(PAPER_BUILDS, "read_paper_document_source"),
    v4("POST", "/api/v4/paper/documents/source/edit", Require(&["tasks"]))
        .operation("api_v1_paper_builds_v4_edit_paper_document_source_8_post")
        .describe(&["paper"], "Apply a journaled edit to one owned paper source file")
        .handler(PAPER_BUILDS, "edit_paper_document_source"),
    v4("POST", "/api/v4/paper/extract-images", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_extract_images_8_post")
        .describe(&["v4"], "api_v1_paper_v4.extract_images_8")
        .undocumented()
        .handler(PAPER_NOTES_REVIEW, "extract_images"),
    v4("POST", "/api/v4/paper/fetch-arxiv", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_fetch_arxiv_6_post")
        .describe(&["v4"], "api_v1_paper_v4.fetch_arxiv_6")
        .undocumented()
        .handler(PAPER_DOCUMENTS, "fetch_arxiv"),
    v4("GET", "/api/v4/paper/library", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_list_library_0_get")
        .describe(&["v4"], "api_v1_paper_v4.list_library_0")
        .undocumented()
        .handler(PAPER_FOLDERS_LIBRARY, "list_library"),
    v4("DELETE", "/api/v4/paper/library/<paper_id>", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_delete_library_entry_4_delete")
        .openapi_path("/api/v4/paper/library/{paper_id}")
        .describe(&["v4"], "api_v1_paper_v4.delete_library_entry_4")
        .undocumented()
        .handler(PAPER_FOLDERS_LIBRARY, "delete_library_entry"),
    v4("GET", "/api/v4/paper/library/<paper_id>", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_get_library_entry_2_get")
        .openapi_path("/api/v4/paper/library/{paper_id}")
        .describe(&["v4"], "api_v1_paper_v4.get_library_entry_2")
        .undocumented()
        .handler(PAPER_FOLDERS_LIBRARY, "get_library_entry"),
    v4("PUT", "/api/v4/paper/library/<paper_id>", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_upsert_library_entry_3_put")
        .openapi_path("/api/v4/paper/library/{paper_id}")
        .describe(&["v4"], "api_v1_paper_v4.upsert_library_entry_3")
        .undocumented()
        .handler(PAPER_FOLDERS_LIBRARY, "upsert_library_entry"),
    v4("POST", "/api/v4/paper/library/prune-broken", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_prune_broken_library_rows_5_post")
        .describe(&["v4"], "api_v1_paper_v4.prune_broken_library_rows_5")
        .undocumented()
        .handler(PAPER_FOLDERS_LIBRARY, "prune_broken_library_rows"),
    v4("GET", "/api/v4/paper/library/summaries", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_list_library_summaries_1_get")
        .describe(&["v4"], "api_v1_paper_v4.list_library_summaries_1")
        .undocumented()
        .handler(PAPER_FOLDERS_LIBRARY, "list_library_summaries"),
    v4("GET", "/api/v4/paper/notes", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_list_paper_notes_10_get")
        .describe(&["v4"], "api_v1_paper_v4.list_paper_notes_10")
        .undocumented()
        .handler(PAPER_NOTES_REVIEW, "list_paper_notes"),
    v4("POST", "/api/v4/paper/notes", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_create_paper_note_11_post")
        .describe(&["v4"], "api_v1_paper_v4.create_paper_note_11")
        .undocumented()
        .handler(PAPER_NOTES_REVIEW, "create_paper_note"),
    v4("DELETE", "/api/v4/paper/notes/<note_id>", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_delete_paper_note_13_delete")
        .openapi_path("/api/v4/paper/notes/{note_id}")
        .describe(&["v4"], "api_v1_paper_v4.delete_paper_note_13")
        .undocumented()
        .handler(PAPER_NOTES_REVIEW, "delete_paper_note"),
    v4("PATCH", "/api/v4/paper/notes/<note_id>", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_update_paper_note_12_patch")
        .openapi_path("/api/v4/paper/notes/{note_id}")
        .describe(&["v4"], "api_v1_paper_v4.update_paper_note_12")
        .undocumented()
        .handler(PAPER_NOTES_REVIEW, "update_paper_note"),
    v4("POST", "/api/v4/paper/openreview/autofill", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_openreview_autofill_7_post")
        .describe(&["v4"], "api_v1_paper_v4.openreview_autofill_7")
        .undocumented()
        .handler(PAPER_NOTES_REVIEW, "openreview_autofill"),
    v4("POST", "/api/v4/paper/podcast/abort/<task_id>", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4__abort_28_post")
        .openapi_path("/api/v4/paper/podcast/abort/{task_id}")
        .describe(&["tasks"], "Abort paper-podcast task")
        .handler(TASKS, "register_task_routes.<locals>._abort"),
    v4("GET", "/api/v4/paper/podcast/audio/<paper_hash>/<mode>/<lang>/<voice>", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_serve_podcast_audio_24_get")
        .openapi_path("/api/v4/paper/podcast/audio/{paper_hash}/{mode}/{lang}/{voice}")
        .describe(&["v4"], "api_v1_paper_v4.serve_podcast_audio_24")
        .undocumented()
        .handler(PAPER_PIPELINE_PODCAST, "serve_podcast_audio"),
    v4("POST", "/api/v4/paper/podcast/lookup", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_lookup_podcast_22_post")
        .describe(&["v4"], "api_v1_paper_v4.lookup_podcast_22")
        .undocumented()
        .handler(PAPER_PIPELINE_PODCAST, "lookup_podcast"),
    v4("GET", "/api/v4/paper/podcast/poll", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_poll_podcast_task_21_get")
        .describe(&["v4"], "api_v1_paper_v4.poll_podcast_task_21")
        .undocumented()
        .handler(PAPER_PIPELINE_PODCAST, "poll_podcast_task"),
    v4("GET", "/api/v4/paper/podcast/script", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_get_podcast_script_23_get")
        .describe(&["v4"], "api_v1_paper_v4.get_podcast_script_23")
        .undocumented()
        .handler(PAPER_PIPELINE_PODCAST, "get_podcast_script"),
    v4("POST", "/api/v4/paper/podcast/start", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_start_podcast_task_18_post")
        .describe(&["v4"], "api_v1_paper_v4.start_podcast_task_18")
        .undocumented()
        .handler(PAPER_PIPELINE_PODCAST, "start_podcast_task"),
    v4("GET", "/api/v4/paper/podcast/status", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_podcast_status_17_get")
        .describe(&["v4"], "api_v1_paper_v4.podcast_status_17")
        .undocumented()
        .handler(PAPER_PIPELINE_PODCAST, "podcast_status"),
    v4("GET", "/api/v4/paper/project-asset", Require(&["agents:paper"]))
        .operation("api_v4_paper_project_asset_get")
        .describe(&["paper"], "Serve an authenticated compiled PDF, figure image, or LaTeX source file inside an owned paper project")
        .raw_success()
        .handler(PAPER_PROJECT_OVERVIEW, "paper_project_asset"),
    v4("GET", "/api/v4/paper/projects", Require(&["agents:paper"]))
        .operation("api_v4_paper_projects_list_get")
        .describe(&["paper"], "List owned paper-centric projects for Paper Mode quick-switching")
        .handler(PAPER_PROJECT_OVERVIEW, "paper_projects_list"),
    v4("GET", "/api/v4/paper/campaigns", Require(&["agents:paper"]))
        .operation("api_v4_paper_campaigns_list_get")
        .describe(&["paper"], "Read owner-scoped DDL submission campaigns, smart venue groups, and cross-project paper inventory")
        .handler(PAPER_CAMPAIGNS, "handle_paper_campaigns"),
    v4("POST", "/api/v4/paper/campaigns", Require(&["agents:paper"]))
        .operation("api_v4_paper_campaigns_create_post")
        .describe(&["paper"], "Create an owner-scoped DDL submission campaign with smart venue collection rules")
        .handler(PAPER_CAMPAIGNS, "handle_paper_campaigns"),
    v4("PUT", "/api/v4/paper/campaigns/<campaign_id>", Require(&["agents:paper"]))
        .operation("api_v4_paper_campaigns_update_put")
        .openapi_path("/api/v4/paper/campaigns/{campaign_id}")
        .describe(&["paper"], "Update an owner-scoped DDL submission campaign, pins, exclusions, or manuscript submission status")
        .handler(PAPER_CAMPAIGNS, "handle_paper_campaign_by_id"),
    v4("DELETE", "/api/v4/paper/campaigns/<campaign_id>", Require(&["agents:paper"]))
        .operation("api_v4_paper_campaigns_delete_delete")
        .openapi_path("/api/v4/paper/campaigns/{campaign_id}")
        .describe(&["paper"], "Delete an owner-scoped DDL submission campaign")
        .handler(PAPER_CAMPAIGNS, "handle_paper_campaign_by_id"),
    v4("POST", "/api/v4/paper/campaigns/<campaign_id>/export", Require(&["agents:paper"]))
        .operation("api_v4_paper_campaigns_export_post")
        .openapi_path("/api/v4/paper/campaigns/{campaign_id}/export")
        .describe(&["paper"], "Collect and export a campaign's submission artifacts (PDF, clean LaTeX source ZIP, audit receipts, OpenReview card, manifest) to an owner directory")
        .handler(PAPER_CAMPAIGNS, "handle_paper_campaign_export"),
    v4("POST", "/api/v4/paper/campaigns/<campaign_id>/bundle.zip", Require(&["agents:paper"]))
        .operation("api_v4_paper_campaigns_bundle_zip_post")
        .openapi_path("/api/v4/paper/campaigns/{campaign_id}/bundle.zip")
        .describe(&["paper"], "Download a deterministic ZIP archive containing a campaign's submission artifacts across all collected papers")
        .raw_success()
        .handler(PAPER_CAMPAIGNS, "handle_paper_campaign_bundle_zip"),
    v4("POST", "/api/v4/paper/submissions/export", Require(&["agents:paper"]))
        .operation("api_v4_paper_submissions_export_post")
        .describe(&["paper"], "Collect and export selected manuscripts or a smart venue group to an owner directory")
        .handler(PAPER_CAMPAIGNS, "handle_paper_submissions_export"),
    v4("POST", "/api/v4/paper/submissions/bundle.zip", Require(&["agents:paper"]))
        .operation("api_v4_paper_submissions_bundle_zip_post")
        .describe(&["paper"], "Download a deterministic ZIP archive for selected manuscripts or a smart venue group")
        .raw_success()
        .handler(PAPER_CAMPAIGNS, "handle_paper_submissions_bundle_zip"),
    v4("GET", "/api/v4/projects/<project_id>/paper-overview", Require(&["agents:paper"]))
        .operation("api_v4_project_paper_overview_get")
        .openapi_path("/api/v4/projects/{project_id}/paper-overview")
        .describe(&["paper", "project"], "Auto-detect paper-centric project and read its manuscript overview, visual assets, and 5-step fast-read guide")
        .handler(PAPER_PROJECT_OVERVIEW, "project_paper_overview"),
    v4("POST", "/api/v4/projects/<project_id>/paper-submission-override", Require(&["agents:paper"]))
        .operation("api_v4_project_paper_submission_override_post")
        .openapi_path("/api/v4/projects/{project_id}/paper-submission-override")
        .describe(&["paper", "project"], "Record or clear a manuscript user submission override (force submit) while preserving the honest gate verdict")
        .handler(PAPER_PROJECT_OVERVIEW, "paper_submission_override"),
    v4("POST", "/api/v4/projects/<project_id>/paper-submission-ledger", Require(&["agents:paper"]))
        .operation("api_v4_project_paper_submission_ledger_post")
        .openapi_path("/api/v4/projects/{project_id}/paper-submission-ledger")
        .describe(&["paper", "project"], "Record an owner-scoped paper submission ledger fact (venue, authors, prior/concurrent submission, source, time) with honest null for unknown fields")
        .handler(PAPER_SUBMISSION_LEDGER, "handle_paper_submission_ledger"),
    v4("GET", "/api/v4/projects/<project_id>/paper-submission-ledger", Require(&["agents:paper"]))
        .operation("api_v4_project_paper_submission_ledger_get")
        .openapi_path("/api/v4/projects/{project_id}/paper-submission-ledger")
        .describe(&["paper", "project"], "Read the owner-scoped paper submission ledger for a project with honest null for unknown fields")
        .handler(PAPER_SUBMISSION_LEDGER, "handle_paper_submission_ledger"),
    v4("POST", "/api/v4/paper/proposals/accept", Require(&["tasks"]))
        .operation("api_v1_paper_builds_v4_accept_paper_edit_proposal_10_post")
        .describe(&["paper"], "Accept selected hunks of an owned paper edit proposal (journaled writes)")
        .handler(PAPER_BUILDS, "accept_paper_edit_proposal"),
    v4("POST", "/api/v4/paper/proposals/get", Require(&["tasks"]))
        .operation("api_v1_paper_builds_v4_get_paper_edit_proposal_9_post")
        .describe(&["paper"], "Read one owned paper edit proposal for the review panel")
        .handler(PAPER_BUILDS, "get_paper_edit_proposal"),
    v4("POST", "/api/v4/paper/proposals/reject", Require(&["tasks"]))
        .operation("api_v1_paper_builds_v4_reject_paper_edit_proposal_11_post")
        .describe(&["paper"], "Reject selected hunks of an owned paper edit proposal")
        .handler(PAPER_BUILDS, "reject_paper_edit_proposal"),
    v4("POST", "/api/v4/paper/qa/abort/<task_id>", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4__abort_26_post")
        .openapi_path("/api/v4/paper/qa/abort/{task_id}")
        .describe(&["tasks"], "Abort paper-qa task")
        .handler(TASKS, "register_task_routes.<locals>._abort"),
    v4("GET", "/api/v4/paper/qa/poll", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_poll_qa_task_32_get")
        .describe(&["v4"], "api_v1_paper_v4.poll_qa_task_32")
        .undocumented()
        .handler(TRANSLATE_WITH_PAPER_NOTES_REVIEW, "poll_qa_task"),
    v4("POST", "/api/v4/paper/qa/start", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_start_qa_task_31_post")
        .describe(&["v4"], "api_v1_paper_v4.start_qa_task_31")
        .undocumented()
        .handler(TRANSLATE_WITH_PAPER_NOTES_REVIEW, "start_qa_task"),
    v4("POST", "/api/v4/paper/recommend", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_recommend_papers_route_38_post")
        .describe(&["v4"], "api_v1_paper_v4.recommend_papers_route_38")
        .undocumented()
        .handler(RESEARCH, "recommend_papers_route"),
    v4("POST", "/api/v4/paper/recommend/abort", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_abort_recommend_task_41_post")
        .describe(&["v4"], "api_v1_paper_v4.abort_recommend_task_41")
        .undocumented()
        .handler(RESEARCH, "abort_recommend_task"),
    v4("GET", "/api/v4/paper/recommend/poll", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_poll_recommend_task_40_get")
        .describe(&["v4"], "api_v1_paper_v4.poll_recommend_task_40")
        .undocumented()
        .handler(RESEARCH, "poll_recommend_task"),
    v4("POST", "/api/v4/paper/recommend/start", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_start_recommend_task_39_post")
        .describe(&["v4"], "api_v1_paper_v4.start_recommend_task_39")
        .undocumented()
        .handler(RESEARCH, "start_recommend_task"),
    v4("POST", "/api/v4/paper/reparse", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_reparse_paper_14_post")
        .describe(&["v4"], "api_v1_paper_v4.reparse_paper_14")
        .undocumented()
        .handler(PAPER_DOCUMENTS_OPEN, "reparse_paper"),
    v4("POST", "/api/v4/paper/report/abort/<task_id>", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4__abort_25_post")
        .openapi_path("/api/v4/paper/report/abort/{task_id}")
        .describe(&["tasks"], "Abort paper-report task")
        .handler(TASKS, "register_task_routes.<locals>._abort"),
    v4("POST", "/api/v4/paper/report/cache", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_get_report_cache_47_post")
        .describe(&["v4"], "api_v1_paper_v4.get_report_cache_47")
        .undocumented()
        .handler(PAPER_PIPELINE, "get_report_cache"),
    v4("GET", "/api/v4/paper/report/export", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_export_report_46_get")
        .describe(&["v4"], "api_v1_paper_v4.export_report_46")
        .raw_success()
        .handler(PAPER_PIPELINE, "export_report"),
    v4("POST", "/api/v4/paper/report/lookup", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_lookup_report_task_45_post")
        .describe(&["v4"], "api_v1_paper_v4.lookup_report_task_45")
        .undocumented()
        .handler(PAPER_PIPELINE, "lookup_report_task"),
    v4("GET", "/api/v4/paper/report/poll", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_poll_report_task_43_get")
        .describe(&["v4"], "api_v1_paper_v4.poll_report_task_43")
        .undocumented()
        .handler(PAPER_PIPELINE, "poll_report_task"),
    v4("POST", "/api/v4/paper/report/start", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_start_report_task_42_post")
        .describe(&["v4"], "api_v1_paper_v4.start_report_task_42")
        .undocumented()
        .handler(PAPER_PIPELINE, "start_report_task"),
    v4("GET", "/api/v4/paper/review/venues", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_list_review_venues_44_get")
        .describe(&["v4"], "api_v1_paper_v4.list_review_venues_44")
        .undocumented()
        .handler(PAPER_PIPELINE, "list_review_venues"),
    v4("POST", "/api/v4/paper/search-arxiv", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_search_arxiv_route_37_post")
        .describe(&["v4"], "api_v1_paper_v4.search_arxiv_route_37")
        .undocumented()
        .handler(RESEARCH, "search_arxiv_route"),
    v4("POST", "/api/v4/paper/translate/abort/<task_id>", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4__abort_27_post")
        .openapi_path("/api/v4/paper/translate/abort/{task_id}")
        .describe(&["tasks"], "Abort paper-translate task")
        .handler(TASKS, "register_task_routes.<locals>._abort"),
    v4("POST", "/api/v4/paper/translate/cache", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_get_translate_cache_36_post")
        .describe(&["v4"], "api_v1_paper_v4.get_translate_cache_36")
        .undocumented()
        .handler(TRANSLATE_WITH_PAPER_NOTES_REVIEW, "get_translate_cache"),
    v4("POST", "/api/v4/paper/translate/lookup", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_lookup_translate_task_35_post")
        .describe(&["v4"], "api_v1_paper_v4.lookup_translate_task_35")
        .undocumented()
        .handler(TRANSLATE_WITH_PAPER_NOTES_REVIEW, "lookup_translate_task"),
    v4("POST", "/api/v4/paper/translate/pdf", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_translate_paper_pdf_16_post")
        .describe(&["v4"], "api_v1_paper_v4.translate_paper_pdf_16")
        .raw_success()
        .handler(TRANSLATE_WITH_PAPER_SYNCTEX, "translate_paper_pdf"),
    v4("GET", "/api/v4/paper/translate/pdf/status", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_paper_pdf_translation_status_15_get")
        .describe(&["v4"], "api_v1_paper_v4.paper_pdf_translation_status_15")
        .undocumented()
        .handler(TRANSLATE_WITH_PAPER_SYNCTEX, "paper_pdf_translation_status"),
    v4("GET", "/api/v4/paper/translate/poll", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_poll_translate_task_34_get")
        .describe(&["v4"], "api_v1_paper_v4.poll_translate_task_34")
        .undocumented()
        .handler(TRANSLATE_WITH_PAPER_NOTES_REVIEW, "poll_translate_task"),
    v4("POST", "/api/v4/paper/translate/start", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_start_translate_task_33_post")
        .describe(&["v4"], "api_v1_paper_v4.start_translate_task_33")
        .undocumented()
        .handler(TRANSLATE_WITH_PAPER_NOTES_REVIEW, "start_translate_task"),
    v4("GET", "/api/v4/paper/video/lookup", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_lookup_video_abstract_20_get")
        .describe(&["v4"], "api_v1_paper_v4.lookup_video_abstract_20")
        .undocumented()
        .handler(PAPER_PIPELINE_PODCAST, "lookup_video_abstract"),
    v4("POST", "/api/v4/paper/video/start", Require(&["agents:paper"]))
        .operation("api_v1_paper_v4_start_video_abstract_task_19_post")
        .describe(&["v4"], "api_v1_paper_v4.start_video_abstract_task_19")
        .undocumented()
        .handler(PAPER_PIPELINE_PODCAST, "start_video_abstract_task"),
    v4("GET", "/api/v4/research/actions/<task_id>/effects", Require(&["conversations"]))
        .operation("api_v1_research_v4_research_action_effects_11_get")
        .openapi_path("/api/v4/research/actions/{task_id}/effects")
        .describe(&["research"], "Inspect durable Research tool intents and unresolved effects")
        .handler(RESEARCH, "research_action_effects"),
    v4("GET", "/api/v4/research/actions/<task_id>/model-calls", Require(&["conversations"]))
        .operation("api_v1_research_v4_research_model_calls_12_get")
        .openapi_path("/api/v4/research/actions/{task_id}/model-calls")
        .describe(&["research"], "Inspect durable Research model call and usage checkpoints")
        .handler(RESEARCH, "research_model_calls"),
    v4("GET", "/api/v4/research/actions/<task_id>/observations", Require(&["conversations"]))
        .operation("api_v1_research_v4_research_action_observations_10_get")
        .openapi_path("/api/v4/research/actions/{task_id}/observations")
        .describe(&["research"], "Recover persisted experiment observation manifests")
        .handler(RESEARCH, "research_action_observations"),
    v4("GET", "/api/v4/research/actions/<task_id>/observations/<int:ordinal>/original", Require(&["conversations"]))
        .operation("api_v1_research_v4_research_action_observation_original_14_get")
        .openapi_path("/api/v4/research/actions/{task_id}/observations/{ordinal}/original")
        .describe(&["research"], "Download a verified original experiment observation")
        .raw_success()
        .handler(RESEARCH, "research_action_observation_original"),
    v4("POST", "/api/v4/research/actions/<task_id>/resume", Require(&["tasks"]))
        .operation("api_v1_research_v4_research_action_resume_16_post")
        .openapi_path("/api/v4/research/actions/{task_id}/resume")
        .describe(&["research"], "Continue an owned interrupted Research action with its original budget")
        .handler(RESEARCH, "research_action_resume"),
    v4("GET", "/api/v4/research/actions/<task_id>/terminal", Require(&["conversations"]))
        .operation("api_v1_research_v4_research_action_terminal_13_get")
        .openapi_path("/api/v4/research/actions/{task_id}/terminal")
        .describe(&["research"], "Read a durable Research action settlement receipt")
        .handler(RESEARCH, "research_action_terminal"),
    v4("GET", "/api/v4/research/actions/unfinished", Require(&["conversations"]))
        .operation("api_v1_research_v4_research_unfinished_actions_17_get")
        .describe(&["research"], "Discover owned unfinished actions for a Research workspace")
        .handler(RESEARCH, "research_unfinished_actions"),
    v4("GET", "/api/v4/research/capabilities", Require(&["conversations"]))
        .operation("api_v1_research_v4_research_capabilities_get_5_get")
        .describe(&["research"], "Discover live provider-neutral research capabilities")
        .handler(RESEARCH, "research_capabilities_get"),
    v4("GET", "/api/v4/research/list", Require(&["conversations"]))
        .operation("api_v1_research_v4_research_list_1_get")
        .describe(&["research"], "List every research direction that has artifacts on disk")
        .handler(RESEARCH, "research_list"),
    v4("GET", "/api/v4/research/lookup", Require(&["conversations"]))
        .operation("api_v1_research_v4_research_lookup_0_get")
        .describe(&["research"], "Look up persisted auto-research artifacts by direction")
        .handler(RESEARCH, "research_lookup"),
    v4("POST", "/api/v4/research/manuscript/scaffold", Require(&["tasks"]))
        .operation("api_v1_research_v4_research_manuscript_scaffold_6_post")
        .describe(&["research"], "Create a bounded conference-paper LaTeX source tree")
        .handler(RESEARCH, "research_manuscript_scaffold"),
    v4("GET", "/api/v4/research/manuscript/source.zip", Require(&["conversations"]))
        .operation("api_v1_research_v4_research_manuscript_export_7_get")
        .describe(&["research"], "Export the current normalized LaTeX source tree as ZIP")
        .raw_success()
        .handler(RESEARCH, "research_manuscript_export"),
    v4("GET", "/api/v4/research/records", Require(&["conversations"]))
        .operation("api_v1_research_v4_research_records_list_8_get")
        .describe(&["research"], "List durable Research run records")
        .handler(RESEARCH, "research_records_list"),
    v4("GET", "/api/v4/research/records/<task_id>", Require(&["conversations"]))
        .operation("api_v1_research_v4_research_record_get_9_get")
        .openapi_path("/api/v4/research/records/{task_id}")
        .describe(&["research"], "Reopen a durable Research run snapshot")
        .handler(RESEARCH, "research_record_get"),
    v4("POST", "/api/v4/research/records/<task_id>/resume", Require(&["tasks"]))
        .operation("api_v1_research_v4_research_record_resume_15_post")
        .openapi_path("/api/v4/research/records/{task_id}/resume")
        .describe(&["research"], "Explicitly resume interrupted Research checkpoints")
        .handler(RESEARCH, "research_record_resume"),
    v4("GET", "/api/v4/research/workspace", Require(&["conversations"]))
        .operation("api_v1_research_v4_research_workspace_get_2_get")
        .describe(&["research"], "Load a versioned Research Foundry production workspace")
        .handler(RESEARCH, "research_workspace_get"),
    v4("PUT", "/api/v4/research/workspace", Require(&["tasks"]))
        .operation("api_v1_research_v4_research_workspace_put_3_put")
        .describe(&["research"], "Commit one Research Foundry workspace revision")
        .handler(RESEARCH, "research_workspace_put"),
    v4("POST", "/api/v4/research/workspace/draft-protocol", Require(&["tasks"]))
        .operation("api_v1_research_v4_research_workspace_draft_protocol_4_post")
        .describe(&["research"], "Draft a frozen experiment protocol from one accepted idea")
        .handler(RESEARCH, "research_workspace_draft_protocol"),
    v4("POST", "/api/v4/translate", Require(&["agents:translate"]))
        .operation("api_v1_translate_v4_translate_text_v1_0_post")
        .describe(&["translate"], "Translate text synchronously")
        .handler(TRANSLATE_WITH_AGENTS_EXT, "translate_text_v1"),
    v4("POST", "/api/v4/translate/abort/<task_id>", Require(&["agents:translate"]))
        .operation("api_v1_translate_v4__abort_6_post")
        .openapi_path("/api/v4/translate/abort/{task_id}")
        .describe(&["translate"], "Abort translate task")
        .handler(TASKS, "register_task_routes.<locals>._abort"),
    v4("POST", "/api/v4/translate/mt-test", Require(&["admin"]))
        .operation("api_v1_translate_v4_mt_test_v1_5_post")
        .describe(&["translate"], "Test a machine translation provider configuration")
        .handler(TRANSLATE_WITH_AGENTS_EXT, "mt_test_v1"),
    v4("POST", "/api/v4/translate/poll-batch", Require(&["agents:translate"]))
        .operation("api_v1_translate_v4_translate_poll_batch_v1_3_post")
        .describe(&["translate"], "Poll multiple translation tasks at once")
        .handler(TRANSLATE_WITH_AGENTS_EXT, "translate_poll_batch_v1"),
    v4("GET", "/api/v4/translate/poll/<task_id>", Require(&["agents:translate"]))
        .operation("api_v1_translate_v4_translate_poll_v1_2_get")
        .openapi_path("/api/v4/translate/poll/{task_id}")
        .describe(&["translate"], "Poll a translation task")
        .handler(TRANSLATE_WITH_AGENTS_EXT, "translate_poll_v1"),
    v4("GET", "/api/v4/translate/previews/<conv_id>", Require(&["agents:translate"]))
        .operation("api_v1_translate_v4_translate_previews_v1_4_get")
        .openapi_path("/api/v4/translate/previews/{conv_id}")
        .describe(&["translate"], "Read completed live translation previews of a conversation's running turns")
        .handler(TRANSLATE_WITH_AGENTS_EXT, "translate_previews_v1"),
    v4("POST", "/api/v4/translate/start", Require(&["agents:translate"]))
        .operation("api_v1_translate_v4_translate_start_v1_1_post")
        .describe(&["translate"], "Start an async translation task")
        .handler(TRANSLATE_WITH_AGENTS_EXT, "translate_start_v1"),
];
