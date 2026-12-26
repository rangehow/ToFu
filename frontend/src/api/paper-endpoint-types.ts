/**
 * Explicit wire DTO interfaces for the Paper Mode HTTP endpoint facade
 * (`frontend/src/api/endpoint-registry/paper.ts`).
 *
 * Covers paper library, upload/reparse, arXiv search/recommend, report/review/
 * deepen/translation/Q&A/podcast/video tasks, reader margin notes, OpenReview
 * autofill, and DDL smart submission campaigns & artifact bundling.
 */
import type { JsonObject } from './endpoint-registry/contracts';

export interface PaperErrorField {
  code?: string;
  message?: string;
  detail?: string;
}

export interface PaperLibraryEntryDto {
  id: string;
  title?: string;
  pdfUrl?: string;
  pdfFilename?: string;
  arxivId?: string;
  parsedText?: string;
  qaHistory?: JsonObject[];
  paperHash?: string;
  images?: unknown[];
  folderId?: string | null;
  pageCount?: number;
  addedAt?: number;
  updatedAt?: number;
  [key: string]: unknown;
}

export interface PaperLibraryListResponse {
  ok?: boolean;
  papers?: PaperLibraryEntryDto[];
  items?: PaperLibraryEntryDto[];
  error?: string | PaperErrorField;
}

export interface PaperLibraryGetResponse {
  ok?: boolean;
  paper?: PaperLibraryEntryDto | null;
  error?: string | PaperErrorField;
}

export interface PaperLibraryUpsertBody {
  id?: string;
  title?: string;
  pdfUrl?: string;
  pdfFilename?: string;
  arxivId?: string;
  parsedText?: string;
  qaHistory?: JsonObject[];
  paperHash?: string;
  images?: unknown[];
  folderId?: string | null;
  pageCount?: number;
  [key: string]: unknown;
}

export interface PaperLibraryUpsertResponse {
  ok?: boolean;
  id?: string;
  paper?: PaperLibraryEntryDto;
  error?: string | PaperErrorField;
}

export interface PaperUploadResponse {
  ok?: boolean;
  pdf_url?: string;
  filename?: string;
  parsed_text?: string;
  paper_hash?: string;
  images?: unknown[];
  total_pages?: number;
  text_length?: number;
  parse_error?: string;
  error?: string;
}

export interface PaperReparseResponse {
  ok?: boolean;
  text?: string;
  total_pages?: number;
  text_length?: number;
  text_hash?: string;
  error?: string;
}

export interface PaperArxivResultDto {
  arxiv_id?: string;
  title?: string;
  authors?: string[];
  summary?: string;
  published?: string;
  primary_category?: string;
  venue?: string;
  why?: string;
}

export interface PaperArxivSearchResponse {
  ok?: boolean;
  results?: PaperArxivResultDto[];
  error?: string | PaperErrorField;
}

export interface PaperRecommendCorrectionDto {
  note?: string;
  paper?: PaperArxivResultDto;
}

export interface PaperRecommendResponse {
  ok?: boolean;
  results?: PaperArxivResultDto[];
  correction?: PaperRecommendCorrectionDto | null;
  error?: string | PaperErrorField;
}

export interface PaperTaskStartResponse {
  ok?: boolean;
  task_id?: string;
  paper_hash?: string;
  status?: string;
  cached?: boolean;
  report?: string;
  report_required?: boolean;
  running?: boolean;
  model?: string;
  meta?: JsonObject;
  error?: string | PaperErrorField;
}

export interface PaperAbortResponse {
  ok?: boolean;
  aborted?: boolean;
  status?: string;
}

export interface PaperReportStartBody {
  paper_hash?: string;
  paper_text?: string;
  lang?: string;
  model?: string;
  force?: boolean;
  project_id?: string;
  manuscript_id?: string;
  venue?: string;
  rebuttal_text?: string;
  session_conv_id?: string;
  [key: string]: unknown;
}

export interface PaperReportLookupResponse {
  ok?: boolean;
  found?: boolean;
  cached?: boolean;
  running?: boolean;
  task_id?: string;
  status?: string;
  paper_hash?: string;
  report?: string;
  content?: string;
  lang?: string;
  model?: string;
  meta?: JsonObject;
  siblings?: string[];
  figures?: unknown[];
  error?: string | PaperErrorField;
}

export interface PaperReportCacheBody {
  paper_hash?: string;
  lang?: string;
  content?: string;
  report?: string;
  meta?: JsonObject;
  [key: string]: unknown;
}

export interface PaperReportCacheResponse {
  ok?: boolean;
  cached?: boolean;
  found?: boolean;
  report?: string;
  content?: string;
  lang?: string;
  paper_hash?: string;
  meta?: JsonObject;
  siblings?: string[];
  figures?: unknown[];
  error?: string | PaperErrorField;
}

export interface PaperDeepenStartBody {
  paper_hash?: string;
  paper_text?: string;
  lang?: string;
  mode?: string;
  section_index?: number;
  section_title?: string;
  section_text?: string;
  model?: string;
  [key: string]: unknown;
}

export interface PaperNoteAnchorDto {
  heading_idx?: number | null;
  char_offset?: number | null;
  quote?: string;
}

export interface PaperNoteDto {
  id: string;
  note: string;
  paper_hash?: string;
  lang?: string;
  anchor?: PaperNoteAnchorDto;
  created_at?: number;
  updated_at?: number;
  [key: string]: unknown;
}

export interface PaperNotesListResponse {
  ok?: boolean;
  notes?: PaperNoteDto[];
  items?: PaperNoteDto[];
}

export interface PaperNoteCreateBody {
  paper_hash?: string;
  lang?: string;
  note: string;
  anchor?: PaperNoteAnchorDto;
  [key: string]: unknown;
}

export interface PaperNoteMutationResponse {
  ok?: boolean;
  note?: PaperNoteDto;
  id?: string;
  deleted?: boolean;
  error?: string;
}

export interface PaperReviewVenueDto {
  key: string;
  label?: string;
  name?: string;
  scale?: string;
  description?: string;
  [key: string]: unknown;
}

export interface PaperReviewVenuesResponse {
  ok?: boolean;
  venues?: PaperReviewVenueDto[];
}

export interface PaperOpenReviewAutofillBody {
  paper_hash: string;
  venue?: string;
  ui_lang?: string;
  [key: string]: unknown;
}

export interface PaperOpenReviewAutofillField {
  field?: string;
  name?: string;
  ok?: boolean;
  reason?: string;
}

export interface PaperOpenReviewAutofillResponse {
  ok?: boolean;
  filled?: PaperOpenReviewAutofillField[];
  message?: string;
  error?: string;
}

export interface PaperQaStartBody {
  paper_hash?: string;
  paper_text?: string;
  question?: string;
  history?: unknown[];
  model?: string;
  lang?: string;
  session_conv_id?: string;
  [key: string]: unknown;
}

export interface PaperTranslateStartBody {
  paper_hash?: string;
  lang?: string;
  target_lang?: string;
  source_lang?: string;
  text?: string;
  model?: string;
  [key: string]: unknown;
}

export interface PaperTranslateCacheResponse {
  ok?: boolean;
  found?: boolean;
  cached?: boolean;
  content?: string;
  translation?: string;
  paper_hash?: string;
  lang?: string;
  meta?: JsonObject;
}

export interface PaperPdfTranslateStatusResponse {
  ok?: boolean;
  configured?: boolean;
  available?: boolean;
  reason?: string;
}

export interface PaperPdfTranslateBody {
  paper_id?: string;
  paper_hash?: string;
  target_lang?: string;
  lang?: string;
  [key: string]: unknown;
}

export interface PaperPodcastStatusResponse {
  ok?: boolean;
  available?: boolean;
  tts_available?: boolean;
  voices?: unknown[];
  modes?: unknown[];
  reason?: string;
}

export interface PaperPodcastStartBody {
  paper_hash: string;
  mode?: string;
  lang?: string;
  voice?: string;
  model?: string;
  force?: boolean;
  [key: string]: unknown;
}

export interface PaperPodcastLookupBody {
  paper_hash: string;
  mode?: string;
  lang?: string;
  voice?: string;
  [key: string]: unknown;
}

export interface PaperPodcastLookupResponse {
  ok?: boolean;
  found?: boolean;
  running?: boolean;
  task_id?: string;
  status?: string;
  report_available?: boolean;
  audio_url?: string;
  model?: string;
  progress?: JsonObject;
  result?: JsonObject;
  error?: string;
}

export interface PaperPodcastScriptResponse {
  ok?: boolean;
  script?: string;
  segments?: unknown[];
  mode?: string;
  lang?: string;
  paper_hash?: string;
}

export interface PaperVideoStartBody {
  paper_hash: string;
  lang?: string;
  model?: string;
  style?: string;
  visual_mode?: string;
  force?: boolean;
  [key: string]: unknown;
}

export interface PaperVideoLookupBody {
  paper_hash: string;
  [key: string]: unknown;
}

export interface PaperVideoLookupResponse {
  ok?: boolean;
  found?: boolean;
  running?: boolean;
  task_id?: string;
  status?: string;
  report_available?: boolean;
  model?: string;
  result?: JsonObject;
  error?: string;
}

// ── DDL Smart Submission Campaigns & Artifact Collection ──

export type SubmissionStage =
  | 'drafting'
  | 'auditing'
  | 'ready'
  | 'packaged'
  | 'submitted'
  | 'withdrawn';

export interface NormalizedVenueInfo {
  family: string;
  year: number | null;
  display: string;
  canonical_key: string;
}

export interface CampaignManuscriptRef {
  project_id: string;
  project_path: string;
  manuscript_id: string;
}

export interface VenuePolicyRuleBrief {
  rule_id: string;
  label: string | null;
  limit: number | null;
  status: string;
}

export interface VenuePolicySummary {
  venue_id: string;
  display_name: string;
  edition: string | null;
  source_url: string | null;
  quote: string | null;
  rules: VenuePolicyRuleBrief[];
}

export interface SubmissionPaperItem {
  key: string;
  project_id: string;
  project_path: string;
  project_name: string;
  lead_conversation_id: string | null;
  lead_name: string | null;
  manuscript_id: string;
  title: string;
  authors: string[];
  abstract_text: string;
  venue_hint: string | null;
  target_venue: string | null;
  normalized_venue: NormalizedVenueInfo | null;
  main_tex_path: string | null;
  pdf_rel_path: string | null;
  pdf_url: string | null;
  compile_status: string;
  compiled_at_ms: number | null;
  pdf_is_stale: boolean;
  page_count: number;
  figure_count: number;
  table_count: number;
  citation_count: number;
  verdict: 'green' | 'amber' | 'red' | 'unknown' | string;
  open_blocker_count: number;
  warning_count: number;
  force_submit: boolean;
  force_submit_reason: string | null;
  panel_score: number | null;
  panel_scale_max: number | null;
  panel_decision: string | null;
  panel_accepted_ccfa: boolean | null;
  review_score: string | null;
  blocking_gaps: string[];
  next_actions: string[];
  source_origin: 'auto' | 'pinned' | string;
  submission_status: SubmissionStage;
  submission_id: string | null;
  submission_note: string | null;
  has_audit_receipts: boolean;
}

export interface SubmissionCampaign {
  id: string;
  title: string;
  venue: string;
  normalized_venue: NormalizedVenueInfo | null;
  venue_aliases: string[];
  cycle: string | null;
  target_count: number | null;
  abstract_deadline_ms: number | null;
  submission_deadline_ms: number | null;
  deadline_timezone: string | null;
  auto_collect: boolean;
  pinned_manuscripts: CampaignManuscriptRef[];
  excluded_manuscripts: CampaignManuscriptRef[];
  export_dir: string | null;
  archived: boolean;
  created_at_ms: number;
  updated_at_ms: number;
  collected_count: number;
  ready_count: number;
  attention_count: number;
  blocker_count: number;
  submitted_count: number;
  packaged_count: number;
  missing_pdf_count: number;
  policy: VenuePolicySummary | null;
  items: SubmissionPaperItem[];
}

export interface SmartVenueGroup {
  key: string;
  venue: string;
  family: string;
  year: number | null;
  paper_count: number;
  ready_count: number;
  attention_count: number;
  blocker_count: number;
  policy: VenuePolicySummary | null;
  items: SubmissionPaperItem[];
}

export interface VenuePresetItem {
  id: string;
  label: string;
  venue: string;
  year: number | null;
}

export interface SubmissionHubData {
  campaigns: SubmissionCampaign[];
  smart_venue_groups: SmartVenueGroup[];
  all_papers: SubmissionPaperItem[];
  venue_presets: VenuePresetItem[];
  scanned_at_ms: number;
}

export interface BundledPaperReceipt {
  order: number;
  slot_dir: string;
  project_id: string;
  project_name: string;
  project_path: string;
  lead_name: string | null;
  lead_conversation_id: string | null;
  manuscript_id: string;
  title: string;
  page_count: number;
  pdf_included: boolean;
  pdf_is_stale: boolean;
  pdf_sha256: string | null;
  latex_source_included: boolean;
  latex_source_file_count: number;
  audit_receipt_files: string[];
  verdict: string;
  preflight_warnings: string[];
}

export interface SubmissionBundleReceipt {
  schema: string;
  bundle_name: string;
  export_path: string | null;
  campaign_id: string | null;
  campaign_title: string | null;
  venue: string | null;
  cycle: string | null;
  generated_at_ms: number;
  paper_count: number;
  ready_count: number;
  warning_count: number;
  missing_pdf_count: number;
  total_bytes: number;
  papers: BundledPaperReceipt[];
}

export interface CreateCampaignInput {
  title: string;
  venue: string;
  venue_aliases?: string[];
  cycle?: string | null;
  target_count?: number | null;
  abstract_deadline_ms?: number | null;
  submission_deadline_ms?: number | null;
  deadline_timezone?: string | null;
  auto_collect?: boolean;
  pinned_manuscripts?: CampaignManuscriptRef[];
  export_dir?: string | null;
}

export interface UpdateCampaignInput {
  title?: string;
  venue?: string;
  venue_aliases?: string[];
  cycle?: string | null;
  target_count?: number | null;
  abstract_deadline_ms?: number | null;
  submission_deadline_ms?: number | null;
  deadline_timezone?: string | null;
  auto_collect?: boolean;
  pin_manuscript?: CampaignManuscriptRef;
  unpin_manuscript?: CampaignManuscriptRef;
  exclude_manuscript?: CampaignManuscriptRef;
  include_manuscript?: CampaignManuscriptRef;
  manuscript_status?: {
    key?: string;
    project_id?: string;
    manuscript_id?: string;
    status: SubmissionStage;
    submission_id?: string | null;
    note?: string | null;
  };
  export_dir?: string | null;
  archived?: boolean;
}

export interface PaperCampaignMutationResponse {
  ok?: boolean;
  campaign?: SubmissionCampaign;
}

export interface PaperCampaignDeleteResponse {
  ok?: boolean;
  deleted?: boolean;
}

export interface PaperSubmissionBundleZipBody {
  venue_key?: string;
  venue?: string;
  manuscript_keys?: string[];
  bundle_name?: string;
}

export interface PaperSubmissionExportBody extends PaperSubmissionBundleZipBody {
  export_dir: string;
  mark_packaged?: boolean;
}

export interface PaperSubmissionExportResponse {
  ok?: boolean;
  receipt?: SubmissionBundleReceipt;
}
