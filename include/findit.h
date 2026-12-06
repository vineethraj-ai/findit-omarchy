/*
 * findit.h — Findit engine C ABI, v5 (append-only; v2 = Wave 1, v3 = Wave 2 freeze 2026-09-15)
 * v5 adds the semantic embedder hooks (findit_set_embed_cb, findit_semantic_available, findit_semantic_stats).
 *
 * v2 is additive over the prototype header: fields are only ever APPENDED
 * to structs, and new functions are added at the end. Existing callers keep
 * working. Functions marked PROTO have relaxed semantics until Wave 1 lands.
 *
 * Threading (PROTO): findit_engine_search MAY invoke the callback
 * synchronously on the calling thread before returning. Callers must
 * copy hits inside the callback. Do not touch UI objects from the
 * callback if the engine ever calls back off the GUI thread.
 */
#ifndef FINDIT_H
#define FINDIT_H

#include <stddef.h>
#include <stdint.h>
#include <stdbool.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct findit_engine findit_engine_t;

typedef enum findit_err {
    FINDIT_OK = 0,
    FINDIT_ERR_INVALID_ARG = 1,
    FINDIT_ERR_NOMEM = 2,
    FINDIT_ERR_IO = 3,
    FINDIT_ERR_NEED_FDA = 4,
    FINDIT_ERR_BUSY = 5,
    FINDIT_ERR_CANCELED = 6,
    FINDIT_ERR_NOT_FOUND = 7,
    FINDIT_ERR_UNSUPPORTED = 8,
    FINDIT_ERR_CORRUPT_SNAPSHOT = 9
} findit_err_t;

typedef enum findit_index_state {
    FINDIT_INDEX_COLD = 0,
    FINDIT_INDEX_LOADING = 1,
    FINDIT_INDEX_READY = 2,
    FINDIT_INDEX_WALKING = 3,     /* first walk in progress; search allowed on partial index */
    FINDIT_INDEX_REFRESHING = 4,
    FINDIT_INDEX_ERROR = 5
} findit_index_state_t;

typedef enum findit_file_kind {
    FINDIT_KIND_UNKNOWN = 0,
    FINDIT_KIND_FILE = 1,
    FINDIT_KIND_DIR = 2,
    FINDIT_KIND_SYMLINK = 3,
    FINDIT_KIND_PACKAGE = 4
} findit_file_kind_t;

enum findit_file_flags {
    FINDIT_FLAG_HIDDEN     = 1u << 0,
    FINDIT_FLAG_DATALESS   = 1u << 1,   /* iCloud / FileProvider placeholder */
    FINDIT_FLAG_UNREADABLE = 1u << 2,
    FINDIT_FLAG_ALIAS      = 1u << 3,
    FINDIT_FLAG_OFFLINE    = 1u << 4    /* v2: volume not mounted (Wave 2) */
};

enum findit_hit_flags {
    FINDIT_HIT_BASENAME_MATCH = 1u << 0,
    FINDIT_HIT_PATH_MATCH     = 1u << 1,
    FINDIT_HIT_RECENT         = 1u << 2,
    FINDIT_HIT_ACRONYM        = 1u << 3,   /* v2: matched via initials */
    FINDIT_HIT_DELETED        = 1u << 4,   /* v2: from history, file is gone */
    FINDIT_HIT_RENAMED        = 1u << 5,   /* v2: found via an old name */
    FINDIT_HIT_CONTENT        = 1u << 6,   /* v3: matched via content: */
    FINDIT_HIT_REPO_ACTIVE    = 1u << 7    /* v3: in the active project (boosted) */
};

/* v2: one highlighted byte range on a hit. `field`: 0 basename, 1 parent
 * name, 2 full path. start/len are bytes within that field. */
typedef struct findit_span {
    uint16_t atom;                   /* index of the query atom (0..7) */
    uint16_t field;
    uint16_t start;
    uint16_t len;
} findit_span_t;

typedef struct findit_config {
    const char *app_support_dir;     /* utf-8, may be NULL in PROTO */
    const char *const *roots;        /* absolute paths, utf-8; PROTO: at least one */
    size_t root_count;
    const char *const *exclude_names;
    size_t exclude_name_count;
    const char *const *exclude_paths;
    size_t exclude_path_count;
    bool index_applications;
    bool index_hidden_files;
    uint32_t max_results;            /* 0 → 50 */
    uint32_t shortlist_max;          /* 0 → 8000 */
    bool use_frizbee;                /* ignored; the Zig scorer is the ranker (D2) */
    /* ---- v2 (appended) ---- */
    bool index_entire_disk;          /* D3: roots become all mounted volumes; never-index list still applies */
    const char *ignore_file;         /* path to a .finditignore (gitignore syntax) or NULL */
    bool persist;                    /* false = in-memory only (tests). Default true. */
    const char *const *bookmark_names; /* named scopes for `in:@name` */
    const char *const *bookmark_paths;
    size_t bookmark_count;
    /* ---- v3 (appended) ---- */
    bool index_content;              /* build content.sqlite (FTS5) on a low-priority thread */
    uint64_t content_max_bytes;      /* per-file body cap; 0 → 2 MB */
    bool keep_offline_volumes;       /* keep per-volume snapshots after eject */
    /* ---- v4 (appended) ---- */
    const char *const *include_exts; /* allowlist; empty = every extension */
    size_t include_ext_count;
    const char *const *exclude_exts; /* always skipped */
    size_t exclude_ext_count;
    /* ---- v5 (appended, ONESHOT) ---- */
    bool index_tags;                 /* [5.3] read Finder tags while walking (`tag:`) */
    bool index_semantic;             /* [7] build semantic.sqlite (`sem:`); needs
                                        index_content and findit_set_embed_cb */
    bool external_content;          /* helper owns body reads/writes; in-process name search */
} findit_config_t;

typedef struct findit_status {
    findit_index_state_t state;
    findit_err_t last_error;
    uint64_t snapshot_gen;
    uint32_t file_count;
    uint32_t pending_live_ops;
    uint32_t pinned_generations;
    uint32_t content_health;         /* previously alignment padding: 0 unknown, 1 healthy, 2 repairing, 3 damaged, 4 off */
    uint64_t snapshot_bytes;
    uint64_t walk_files_seen;
    uint64_t walk_files_indexed;
    char message[160];               /* utf-8, NUL-terminated */
    /* ---- v2 (appended) ---- */
    uint32_t delta_ops;              /* live ops not yet compacted */
    uint32_t history_count;          /* rename/delete records retained */
    uint64_t last_fsevent_ms;        /* unix ms of the last applied FSEvent, 0 if none */
    uint64_t compact_count;
    uint64_t launch_mmap_ns;         /* time to map the snapshot at start */
    /* ---- v3 (appended) ---- */
    uint32_t content_files;          /* bodies indexed */
    uint32_t content_pending;        /* bodies queued */
    uint32_t volumes_offline;        /* offline volumes still searchable */
    uint32_t repo_count;             /* git repos detected */
} findit_status_t;

/* POD hit. path_off/path_len index into the accompanying path_blob. */
typedef struct findit_hit {
    uint32_t file_id;
    uint16_t score;                  /* 0..1000 */
    uint16_t flags;                  /* findit_hit_flags */
    uint32_t path_off;
    uint32_t path_len;               /* bytes, no NUL */
    uint32_t basename_off;           /* relative to path_off */
    uint32_t basename_len;
    uint64_t size;
    int64_t  mtime_ns;
    uint32_t kind;                   /* findit_file_kind_t */
    uint32_t file_flags;             /* findit_file_flags */
    /* ---- v2 (appended) ---- */
    uint32_t match_mask;             /* bit i set = query atom i matched this hit */
    uint32_t spans_off;              /* index into findit_hits_t.spans */
    uint32_t spans_len;              /* number of spans for this hit */
    uint32_t repo_id;                /* 0 = none (Wave 2 project-aware ranking) */
} findit_hit_t;

typedef struct findit_hits {
    findit_hit_t *items;
    size_t count;
    char *path_blob;                 /* utf-8 concatenation; not one C string */
    size_t path_blob_len;
    uint64_t query_id;
    uint64_t snapshot_gen;           /* generation searched */
    uint64_t elapsed_ns;
    /* ---- v2 (appended) ---- */
    findit_span_t *spans;            /* engine-owned like items; copy in the callback */
    size_t spans_count;
    uint32_t candidates;             /* trigram AND size before prerank */
    uint32_t scored;                 /* rows scored */
    uint32_t atom_count;             /* atoms after parsing (filters excluded) */
    uint32_t filter_error;           /* 0 ok; else byte offset+1 of the bad filter in the query */
} findit_hits_t;

typedef struct findit_file_info {
    uint32_t file_id;
    uint32_t kind;
    uint32_t file_flags;
    uint64_t size;
    int64_t  mtime_ns;
    uint64_t inode;
    char *path;                      /* heap, NUL-terminated; findit_file_info_free */
} findit_file_info_t;

typedef enum findit_log_level {
    FINDIT_LOG_ERROR = 0,
    FINDIT_LOG_WARN = 1,
    FINDIT_LOG_INFO = 2,
    FINDIT_LOG_DEBUG = 3
} findit_log_level_t;

/*
 * hits is engine-owned until the callback returns. Copy, do not retain.
 * Canceled searches do not invoke cb.
 */
typedef void (*findit_search_cb)(void *user, findit_err_t err, const findit_hits_t *hits);
typedef void (*findit_status_cb)(void *user, const findit_status_t *status);
typedef void (*findit_log_cb)(void *user, findit_log_level_t level, const char *msg);

/* Starts the walk on a background thread and returns immediately.
 * status_cb (may be NULL) fires from the walker thread on progress and completion. */
findit_engine_t *findit_engine_new(const findit_config_t *config,
                                   findit_status_cb status_cb, void *status_user,
                                   findit_err_t *out_err);

/* Stops walker, joins threads, frees. No callback fires after return. */
void findit_engine_free(findit_engine_t *engine);

findit_err_t findit_engine_status(findit_engine_t *engine, findit_status_t *out);

/* Empty query → recents (PROTO: most recently modified, cap 30).
 * Engine copies query bytes before return. PROTO: callback may run synchronously. */
findit_err_t findit_engine_search(findit_engine_t *engine, uint64_t query_id,
                                  const char *query, size_t query_len,
                                  findit_search_cb cb, void *user);

/* Cancel query IDs <= query_id in the same domain (below 1<<62, or at/above).
 * Lock-free and monotonic. UINT64_MAX searches are never canceled.
 * A canceled search calls back once with FINDIT_ERR_CANCELED and NULL hits,
 * then returns FINDIT_ERR_CANCELED. Already delivered callbacks are unchanged. */
void findit_engine_cancel(findit_engine_t *engine, uint64_t query_id);

findit_err_t findit_engine_file_info(findit_engine_t *engine, uint32_t file_id,
                                     findit_file_info_t *out);

/* PROTO: records into an in-memory recents list; not persisted. */
findit_err_t findit_engine_record_open(findit_engine_t *engine,
                                       const char *path, size_t path_len);

void findit_string_free(char *s);
void findit_file_info_free(findit_file_info_t *info);

void findit_set_log_cb(findit_log_cb cb, void *user);

/* ---- v5 (appended, ONESHOT section 7): on-device semantic search ---- */

/* Fills `out` with `dim` floats describing `text`. Return 0 on success, any
 * other value to decline. MUST be thread-safe: the content indexer thread and
 * the search path both call it.
 *
 * The engine owns the vector store and the cosine search but never a model:
 * the host registers one. This port does not ship an embedder; tests may
 * register a deterministic hash embedder. Nothing is ever sent off the machine. */
typedef int (*findit_embed_cb)(void *user, const char *text, size_t text_len,
                               float *out, size_t dim);

/* Registers (cb = NULL unregisters) the process-wide embedder. With none
 * registered, `sem:` reports filter_error instead of returning nothing. */
void findit_set_embed_cb(findit_embed_cb cb, void *user, size_t dim);

/* Non-zero when an embedder is registered. */
int findit_semantic_available(void);

/* Vectors stored and bytes semantic.sqlite occupies (including -wal/-shm),
 * for the Settings row. Either out pointer may be NULL. */
findit_err_t findit_semantic_stats(findit_engine_t *engine,
                                   uint32_t *out_vectors, uint64_t *out_bytes);

/* ======================= v2 additions (Wave 1) ======================= */

/* Query grammar (parsed engine-side; see docs/QUERY.md): atoms, `ext:`,
 * `size:`, `dm:`, `path:`, `in:`, `kind:`, `is:`, `!` negation, "exact". */

/* Scope every following search to abs_path (subtree). NULL clears. */
findit_err_t findit_engine_set_scope(findit_engine_t *engine, const char *abs_path);

/* Rename / delete lineage of a file, newest first, as a JSON array:
 * [{"ts_ms":1726000000000,"kind":"rename","from":"/a/Draft.md","to":"/a/Final.md"}, ...]
 * kind ∈ rename | delete | create. *out_json is heap; findit_string_free. */
findit_err_t findit_engine_history(findit_engine_t *engine, uint32_t file_id, char **out_json);

/* Where did the file that used to live at old_path go? FINDIT_ERR_NOT_FOUND
 * if unknown. On success `out` describes the current file (or the last
 * known record with FINDIT_FLAG bits if it was deleted). */
findit_err_t findit_engine_history_lookup(findit_engine_t *engine,
                                          const char *old_path, size_t old_path_len,
                                          findit_file_info_t *out);

/* Force a compact now (tests, Diagnostics). Blocks until published. */
findit_err_t findit_engine_compact(findit_engine_t *engine);

/* Apply a new config (roots, excludes, ignore file, entire-disk). Queues a
 * rescan of changed roots. FINDIT_ERR_BUSY only while freeing; FINDIT_ERR_IO
 * if the persisted root-scope marker cannot be invalidated safely. */
findit_err_t findit_engine_reload_config(findit_engine_t *engine, const findit_config_t *config);

/* Full walk of every root from scratch (Settings → Reindex). */
findit_err_t findit_engine_reindex(findit_engine_t *engine);

/* ======================= v3 additions (Wave 2) ======================= */

/* Content snippets for a hit, for the preview's jump-to-line. JSON array
 * [{"line":12,"col":4,"text":"…the matching line…"}] capped at 20 entries,
 * newest-first is NOT implied; ordered by line. Host-extracted documents add
 * optional "anchor", "page", "origin" and "unverified" (docs/INDEX-API.md).
 * *out_json heap; string_free. */
findit_err_t findit_engine_content_snippets(findit_engine_t *engine, uint32_t file_id,
                                            const char *query, size_t query_len,
                                            char **out_json);

/* Git repository info for hit.repo_id: {"root":"/…","name":"findit",
 * "last_activity_ms":…,"active":true}. FINDIT_ERR_NOT_FOUND for 0/unknown. */
findit_err_t findit_engine_repo_info(findit_engine_t *engine, uint32_t repo_id, char **out_json);

/* Context hint from the app: the frontmost Finder folder or document path,
 * or NULL. Used for the active-project boost and `in:.` scoping. */
findit_err_t findit_engine_set_context(findit_engine_t *engine, const char *abs_path);

/* Known volumes: [{"volume_id":…,"name":"Backup-2TB","mounted":false,
 * "root":"/Volumes/Backup-2TB","file_count":…,"last_seen_ms":…}]. */
findit_err_t findit_engine_volumes(findit_engine_t *engine, char **out_json);

/* Drop the retained snapshot of an offline volume. */
findit_err_t findit_engine_forget_volume(findit_engine_t *engine, uint32_t volume_id);

/* Mac 2.0 (M2-090), additive symbol 25: serve this engine's live index to
 * same-user local clients over a Unix domain socket at socket_path (absolute,
 * at most 103 bytes; normally <app_support_dir>/live-index.sock). The parent
 * directory is forced to 0700 and the socket is created 0600; connections
 * from other users are refused. A stale socket left by a crashed server is
 * replaced. Calling again restarts the server; NULL stops it. The engine
 * stops the server itself in findit_engine_free. Errors: INVALID_ARG (bad
 * path), BUSY (engine stopping, or another live server owns the path while
 * this engine holds no writer lock), IO. Protocol: docs/INDEX-API.md.
 * socket_path may instead be a JSON object (first byte '{'):
 * {"socket":"<absolute path>","preview_text":false}. preview_text (raw,
 * redacted file text for any same-user client) is served only when true;
 * a plain path leaves it off. */
findit_err_t findit_engine_live_service(findit_engine_t *engine, const char *socket_path);

#ifdef __cplusplus
}
#endif

#endif /* FINDIT_H */
