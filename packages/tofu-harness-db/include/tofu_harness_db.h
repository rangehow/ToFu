/*
 * tofu_harness_db.h — Stable C ABI for tofu-harness-db (cdylib).
 *
 * Dual-licensed under MIT OR Apache-2.0.
 *
 * Usage summary:
 *   TofuHarnessHandle *db = NULL;
 *   int32_t rc = tofu_harness_open("/path/to/store", TOFU_HARNESS_DURABILITY_STRICT, &db);
 *   char *resp = NULL, *err = NULL;
 *   rc = tofu_harness_exec_json(db, "create_session",
 *       "{\"scope\":{\"tenant_id\":\"acme\",\"owner_id\":\"agent\"},\"title\":\"Demo\"}",
 *       &resp, &err);
 *   if (resp) tofu_harness_free_string(resp);
 *   if (err)  tofu_harness_free_string(err);
 *   tofu_harness_close(db);
 */

#ifndef TOFU_HARNESS_DB_H
#define TOFU_HARNESS_DB_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Status codes */
#define TOFU_HARNESS_OK              0
#define TOFU_HARNESS_ERR_NULL_PTR   -1
#define TOFU_HARNESS_ERR_INVALID_ARG -2
#define TOFU_HARNESS_ERR_ENGINE     -3
#define TOFU_HARNESS_ERR_PANIC      -99

/* WAL durability tiers */
#define TOFU_HARNESS_DURABILITY_STRICT 0u
#define TOFU_HARNESS_DURABILITY_NORMAL 1u

/* Opaque thread-safe database handle */
typedef struct TofuHarnessHandle TofuHarnessHandle;

/*
 * Opens or initializes a tofu-harness-db store at `path_utf8`.
 *
 * Returns TOFU_HARNESS_OK (0) on success and writes a heap-allocated handle
 * into `*out_handle`. The caller must release it via `tofu_harness_close`.
 */
int32_t tofu_harness_open(
    const char *path_utf8,
    uint32_t durability,
    TofuHarnessHandle **out_handle
);

/*
 * Closes and frees a handle returned by `tofu_harness_open`.
 * Passing NULL is a safe no-op.
 */
void tofu_harness_close(TofuHarnessHandle *handle);

/*
 * Dispatches any HarnessDb operation using UTF-8 JSON payloads.
 *
 * Supported `op_utf8` values:
 *   Sessions:    "create_session", "get_session", "list_sessions", "delete_session"
 *   Branches:    "fork_branch", "get_branch", "list_branches", "delete_branch",
 *                "diff_branches", "merge_branch"
 *   Execution:   "commit_frame", "get_step", "list_steps", "read_context_since",
 *                "recover_frontier", "compact_history"
 *   Memory:      "upsert_memory", "delete_memory", "search_memory"
 *   Checkpoints: "put_checkpoint", "get_checkpoint", "list_checkpoints", "time_travel_fork"
 *   Artifacts:   "put_artifact", "get_artifact"
 *   Analytics:   "sql.query"
 *   Cloud Sync:  "cloud.push", "cloud.pull_branch"
 *   Maintenance: "checkpoint_storage", "collect_garbage", "backup_incremental", "maintenance.stats"
 *
 * On TOFU_HARNESS_OK, `*out_resp_json` receives a NUL-terminated JSON string.
 * On error, `*out_err_json` (if non-NULL) receives a structured JSON error string.
 * Both strings MUST be freed with `tofu_harness_free_string`.
 */
int32_t tofu_harness_exec_json(
    TofuHarnessHandle *handle,
    const char *op_utf8,
    const char *req_json_utf8,
    char **out_resp_json,
    char **out_err_json
);

/*
 * Frees a NUL-terminated string returned by `tofu_harness_exec_json`.
 * Passing NULL is a safe no-op.
 */
void tofu_harness_free_string(char *ptr);

#ifdef __cplusplus
}
#endif

#endif /* TOFU_HARNESS_DB_H */
