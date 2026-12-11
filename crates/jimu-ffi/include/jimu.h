#ifndef JIMU_H
#define JIMU_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct JimuSession JimuSession;
typedef struct JimuHttpStream JimuHttpStream;
typedef struct JimuToolCompletion JimuToolCompletion;
typedef struct JimuMiddlewareCompletion JimuMiddlewareCompletion;

typedef enum JimuStatus {
    JIMU_OK = 0,
    JIMU_ERR_INVALID_ARGUMENT = 1,
    JIMU_ERR_BUSY = 2,
    JIMU_ERR_CLOSED = 3,
    JIMU_ERR_NOT_FOUND = 4,
    JIMU_ERR_IO = 5,
    JIMU_ERR_INTERNAL = 6,
    JIMU_ERR_CANCELLED = 7,
    JIMU_ERR_BACKPRESSURE = 8,
    JIMU_ERR_CORRUPT_SESSION = 9
} JimuStatus;

typedef enum JimuHttpErrorKind {
    JIMU_HTTP_OK = 0,
    JIMU_HTTP_ERR_ABORTED = 1,
    JIMU_HTTP_ERR_TIMEOUT = 2,
    JIMU_HTTP_ERR_NETWORK = 3
} JimuHttpErrorKind;

/* ---- Host Streaming HTTP Transport Callbacks ---- */

typedef void (*JimuHttpStartFn)(
    void *ctx,
    uint64_t request_id,
    const char *request_json,
    const uint8_t *body_ptr,
    size_t body_len,
    JimuHttpStream *stream
);

typedef void (*JimuHttpCancelFn)(
    void *ctx,
    uint64_t request_id
);

typedef void (*JimuVoidDoneFn)(
    void *ctx
);

typedef struct JimuHttpCallbacks {
    void *ctx;
    JimuHttpStartFn start;
    JimuHttpCancelFn cancel;
    JimuVoidDoneFn destroy;
} JimuHttpCallbacks;

/* ---- Host Native Async Tool Callbacks ---- */

typedef void (*JimuToolExecuteFn)(
    void *ctx,
    uint64_t call_handle_id,
    const char *tool_call_id,
    const char *tool_name,
    const char *args_json,
    JimuToolCompletion *completion
);

typedef void (*JimuToolCancelFn)(
    void *ctx,
    uint64_t call_handle_id
);

typedef struct JimuToolCallbacks {
    void *ctx;
    JimuToolExecuteFn execute;
    JimuToolCancelFn cancel;
} JimuToolCallbacks;

/* ---- Host Tool Middleware Hook Callbacks ---- */

typedef void (*JimuMiddlewareHookFn)(
    void *ctx,
    uint64_t call_handle_id,
    const char *payload_json,
    JimuMiddlewareCompletion *completion
);

typedef void (*JimuMiddlewareCancelFn)(
    void *ctx,
    uint64_t call_handle_id
);

typedef struct JimuMiddlewareCallbacks {
    void *ctx;
    JimuMiddlewareHookFn before_tool_call;
    JimuMiddlewareHookFn after_tool_call;
    JimuMiddlewareHookFn approve_server_tool;
    JimuMiddlewareCancelFn cancel;
} JimuMiddlewareCallbacks;

/* ---- Event & Async Completion Callbacks ---- */

typedef void (*JimuEventFn)(
    void *ctx,
    const char *event_json
);

typedef void (*JimuStreamDoneFn)(
    void *ctx,
    JimuStatus status,
    const char *error_message
);

typedef void (*JimuResultDoneFn)(
    void *ctx,
    JimuStatus status,
    const char *result_json,
    const char *error_message
);

/* ---- Memory Management ---- */

void jimu_string_free(char *ptr);

/* ---- HTTP Stream Sink Functions (called by host) ---- */

JimuStatus jimu_http_on_response(
    JimuHttpStream *stream,
    uint16_t status_code,
    const char *headers_json
);

JimuStatus jimu_http_push_chunk(
    JimuHttpStream *stream,
    const uint8_t *data,
    size_t len
);

void jimu_http_finish(
    JimuHttpStream *stream,
    int32_t error_kind,
    const char *error_message
);

/* ---- Tool Completion Functions (called by host) ---- */

JimuStatus jimu_tool_update(
    JimuToolCompletion *completion,
    const char *result_json
);

void jimu_tool_complete(
    JimuToolCompletion *completion,
    const char *result_json,
    const char *error_message
);

/* Complete a middleware hook invocation. Pass NULL for result_json to leave unchanged. */
void jimu_middleware_complete(
    JimuMiddlewareCompletion *completion,
    const char *result_json
);

/* ---- Independent Workspace Tools ---- */

typedef struct JimuBuiltinEnv JimuBuiltinEnv;
typedef struct JimuBuiltinTool JimuBuiltinTool;
typedef struct JimuBuiltinRun JimuBuiltinRun;
typedef struct JimuBuiltinEnvCompletion JimuBuiltinEnvCompletion;

typedef void (*JimuBuiltinEnvProviderFn)(void *ctx, JimuBuiltinEnvCompletion *completion);

typedef struct JimuBuiltinCallbacks {
    void *ctx;
    JimuBuiltinEnvProviderFn environment;
    JimuEventFn background_event;
    JimuVoidDoneFn exec_sessions_changed;
    JimuVoidDoneFn destroy;
} JimuBuiltinCallbacks;

/* Config JSON takes cwd, optional max_output_bytes and default_exec_timeout_ms.
 * Either callbacks table may be NULL. On success the environment owns the callback
 * contexts until their destroy functions run. On failure ownership stays with the caller.
 * Background callbacks run on worker threads and must enqueue and return promptly. */
JimuBuiltinEnv *jimu_builtin_env_create(
    const char *config_json,
    const JimuBuiltinCallbacks *callbacks,
    const JimuHttpCallbacks *http_callbacks,
    char **out_error
);

/* Complete exactly once per environment request. Pass a JSON object of strings or NULL. */
void jimu_builtin_env_complete(JimuBuiltinEnvCompletion *completion, const char *environment_json);

/* Shutdown cancels active calls, reaps background processes and then calls on_done.
 * Destroy starts the same shutdown and frees the handle without waiting. */
void jimu_builtin_env_shutdown(JimuBuiltinEnv *env, void *ctx, JimuVoidDoneFn on_done);
void jimu_builtin_env_destroy(JimuBuiltinEnv *env);

/* Lists currently running exec_command sessions as a JSON array (empty on iOS). */
JimuStatus jimu_builtin_env_list_exec_sessions(
    JimuBuiltinEnv *env,
    char **out_json,
    char **out_error
);

/* Requests termination of a running exec_command session by ID (false on iOS). */
JimuStatus jimu_builtin_env_kill_exec_session(
    JimuBuiltinEnv *env,
    uint32_t session_id,
    bool *out_killed,
    char **out_error
);

/* Moves a running foreground exec_command session (or all foreground sessions when session_id == 0)
 * to the background without terminating it (false on iOS). */
JimuStatus jimu_builtin_env_background_exec_session(
    JimuBuiltinEnv *env,
    uint32_t session_id,
    bool *out_backgrounded,
    char **out_error
);

/* Attaches a workspace environment's background tool events directly to a session's
 * wakeup inbox (no-op returning JIMU_OK on iOS) while preserving host callbacks. */
JimuStatus jimu_builtin_env_attach_session(
    JimuBuiltinEnv *env,
    JimuSession *session,
    char **out_error
);

JimuBuiltinTool *jimu_builtin_tool_read(JimuBuiltinEnv *env, char **out_error);
JimuBuiltinTool *jimu_builtin_tool_write(JimuBuiltinEnv *env, char **out_error);
JimuBuiltinTool *jimu_builtin_tool_edit(JimuBuiltinEnv *env, char **out_error);
JimuBuiltinTool *jimu_builtin_tool_find(JimuBuiltinEnv *env, char **out_error);
JimuBuiltinTool *jimu_builtin_tool_grep(JimuBuiltinEnv *env, char **out_error);
JimuBuiltinTool *jimu_builtin_tool_sleep(JimuBuiltinEnv *env, char **out_error);
JimuBuiltinTool *jimu_builtin_tool_web_fetch(JimuBuiltinEnv *env, char **out_error);

/* Subprocess constructors report an invalid argument on iOS. */
JimuBuiltinTool *jimu_builtin_tool_exec_command_oneshot(JimuBuiltinEnv *env, char **out_error);
JimuBuiltinTool *jimu_builtin_tool_exec_command(JimuBuiltinEnv *env, char **out_error);
JimuBuiltinTool *jimu_builtin_tool_write_stdin(JimuBuiltinEnv *env, char **out_error);
JimuBuiltinTool *jimu_builtin_tool_monitor(JimuBuiltinEnv *env, char **out_error);

JimuBuiltinTool *jimu_builtin_tool_override(
    const JimuBuiltinTool *tool, const char *override_json, char **out_error
);
char *jimu_builtin_tool_definition_json(const JimuBuiltinTool *tool);
bool jimu_builtin_tool_is_sequential(const JimuBuiltinTool *tool);

/* A successful start calls done exactly once. The caller owns the run handle and
 * must destroy it, independently of tool lifetime. Progress and result JSON are
 * borrowed for the duration of each callback. */
JimuBuiltinRun *jimu_builtin_tool_execute(
    const JimuBuiltinTool *tool,
    const char *call_id,
    const char *arguments_json,
    void *ctx,
    JimuEventFn progress,
    JimuResultDoneFn done,
    char **out_error
);
void jimu_builtin_tool_cancel(const JimuBuiltinRun *run);
void jimu_builtin_run_destroy(JimuBuiltinRun *run);
void jimu_builtin_tool_destroy(JimuBuiltinTool *tool);

/* ---- Session Lifecycle & Operations ---- */

JimuStatus jimu_session_open(
    const char *config_json,
    JimuHttpCallbacks http_callbacks,
    JimuToolCallbacks tool_callbacks,
    JimuMiddlewareCallbacks middleware_callbacks,
    JimuSession **out_session,
    char **out_error
);

void jimu_session_close(
    JimuSession *session,
    void *ctx,
    JimuVoidDoneFn on_done
);

void jimu_session_destroy(JimuSession *session);

JimuStatus jimu_session_prompt_start(
    JimuSession *session,
    const char *prompt_json,
    void *ctx,
    JimuEventFn on_event,
    JimuStreamDoneFn on_done,
    char **out_error
);

/* Enqueues a background wakeup notification into the session's wakeup inbox. */
JimuStatus jimu_session_enqueue_background_event(
    JimuSession *session,
    const char *notification_json,
    char **out_error
);

/* Starts a background turn if pending wakeup notifications are ready.
 * Sets `*out_started` (when non-NULL) to true if a turn started (in which case
 * `on_event` and `on_done` will be invoked), or false if the inbox was empty/paused
 * (in which case `on_done` is NOT invoked and status is JIMU_OK). */
JimuStatus jimu_session_run_background_turn(
    JimuSession *session,
    void *ctx,
    JimuEventFn on_event,
    JimuStreamDoneFn on_done,
    bool *out_started,
    char **out_error
);

bool jimu_session_steer(
    JimuSession *session,
    const char *id,
    const char *text,
    bool is_meta
);

bool jimu_session_steer_content(
    JimuSession *session,
    const char *steer_json
);

JimuStatus jimu_session_follow_up(
    JimuSession *session,
    const char *id,
    const char *text,
    bool is_meta,
    char **out_error
);

void jimu_session_interrupt(
    JimuSession *session,
    void *ctx,
    JimuVoidDoneFn on_done
);

JimuStatus jimu_session_set_context(
    JimuSession *session,
    const char *name,
    const char *text,
    bool *out_changed,
    char **out_error
);

JimuStatus jimu_session_append_named_context(
    JimuSession *session,
    const char *name,
    const char *text,
    char **out_error
);

JimuStatus jimu_session_append_meta(
    JimuSession *session,
    const char *text,
    char **out_error
);

JimuStatus jimu_session_set_name(
    JimuSession *session,
    const char *name,
    char **out_normalized,
    char **out_error
);

JimuStatus jimu_session_set_system_prompt(
    JimuSession *session,
    const char *prompt,
    char **out_error
);

JimuStatus jimu_session_set_model(
    JimuSession *session,
    const char *model_json,
    char **out_error
);

JimuStatus jimu_session_set_thinking_level(
    JimuSession *session,
    const char *level_str,
    char **out_error
);

JimuStatus jimu_session_set_fast(
    JimuSession *session,
    bool fast,
    char **out_error
);

JimuStatus jimu_session_set_api_key(
    JimuSession *session,
    const char *api_key,
    char **out_error
);

JimuStatus jimu_session_upsert_tools(
    JimuSession *session,
    const char *tools_json,
    char **out_error
);

JimuStatus jimu_session_remove_tools(
    JimuSession *session,
    const char *names_json,
    size_t *out_removed,
    char **out_error
);

void jimu_session_compact(
    JimuSession *session,
    void *ctx,
    JimuResultDoneFn on_done
);

JimuStatus jimu_session_fork(
    JimuSession *session,
    const char *entry_id,
    char **out_error
);

JimuStatus jimu_session_entries(
    JimuSession *session,
    char **out_json,
    char **out_error
);

JimuStatus jimu_session_info(
    JimuSession *session,
    char **out_json,
    char **out_error
);

JimuStatus jimu_session_reload_skills(
    JimuSession *session,
    bool *out_changed,
    char **out_error
);

JimuStatus jimu_session_reload_instructions(
    JimuSession *session,
    bool *out_changed,
    char **out_error
);

/* Returns the instruction catalog as JSON. Free the returned string with jimu_string_free. */
char *jimu_discover_instructions(const char *config_json, char **out_error);

/* ---- Skill Discovery ---- */

char *jimu_discover_skills(
    const char *roots_json,
    char **out_error
);

char *jimu_parse_codex_catalog(const char *response_json, char **out_error);

char *jimu_discover_skills_with_config(const char *config_json, char **out_error);

/* Collects canonical watch directories for a SkillDiscoveryConfig JSON.
 * Returns a JSON array of path strings. Free with `jimu_string_free`. */
char *jimu_collect_skill_watch_dirs(const char *config_json, char **out_error);

/* ---- OpenAI Codex OAuth & Model Catalog ---- */

/* Generates PKCE verifier/challenge, random state, and Codex authorization URL.
 * `redirect_uri` may be NULL to use the default redirect URI.
 * Returns JSON `CodexAuthorizationRequest`. Free with `jimu_string_free`. */
char *jimu_codex_oauth_begin(const char *redirect_uri, char **out_error);

/* Decodes the unverified middle payload segment of a JWT into JSON.
 * Returns NULL if invalid. Free with `jimu_string_free`. */
char *jimu_codex_oauth_decode_jwt_claims(const char *token);

/* Async Codex OAuth operations backed by `jimu-ai::oauth` + host `JimuHttpCallbacks`.
 * Rust always takes ownership of `http_callbacks` (invoking `destroy` once) and
 * invokes `on_done` exactly once. */
void jimu_codex_oauth_exchange(
    const char *request_json,
    JimuHttpCallbacks http_callbacks,
    void *ctx,
    JimuResultDoneFn on_done
);

void jimu_codex_oauth_refresh(
    const char *credentials_json,
    JimuHttpCallbacks http_callbacks,
    void *ctx,
    JimuResultDoneFn on_done
);

void jimu_codex_fetch_models(
    const char *request_json,
    JimuHttpCallbacks http_callbacks,
    void *ctx,
    JimuResultDoneFn on_done
);

/* ---- Tool Permission Policy (Single Source of Truth from jimu-tools) ---- */

typedef enum JimuPermissionMode {
    JIMU_PERMISSION_DEFAULT = 0,
    JIMU_PERMISSION_ACCEPT_EDITS = 1,
    JIMU_PERMISSION_PLAN = 2,
    JIMU_PERMISSION_BYPASS_PERMISSIONS = 3
} JimuPermissionMode;

typedef enum JimuToolPermissionClass {
    JIMU_TOOL_PERMISSION_GATEWAY = 0,
    JIMU_TOOL_PERMISSION_READ_ONLY = 1,
    JIMU_TOOL_PERMISSION_EDIT = 2,
    JIMU_TOOL_PERMISSION_EXECUTE = 3
} JimuToolPermissionClass;

typedef struct JimuToolPermissionEvaluation {
    JimuToolPermissionClass permission_class;
    bool requires_approval;
    bool blocked_in_plan;
} JimuToolPermissionEvaluation;

/* Evaluates a tool's permission classification, approval requirement under `mode`,
 * and Plan-mode block status using Rust `jimu_tools` as single source of truth. */
JimuStatus jimu_tool_permission_evaluate(
    const char *tool_name,
    JimuPermissionMode mode,
    JimuToolPermissionEvaluation *out_evaluation,
    char **out_error
);

/* Parses a permission mode wire/config string (accepting canonical names and aliases). */
JimuStatus jimu_permission_mode_parse(
    const char *raw,
    JimuPermissionMode *out_mode,
    char **out_error
);

/* Returns the static NUL-terminated Plan-mode denial message (do not free). */
const char *jimu_plan_mode_denial_message(void);

#ifdef __cplusplus
}
#endif

#endif /* JIMU_H */
