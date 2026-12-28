#pragma once

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct bl_engine bl_engine_t;
typedef struct bl_stream bl_stream_t;

enum bl_status {
  BL_OK = 0,
  BL_ERR_INVALID = 1,
  BL_ERR_NOT_FOUND = 2,
  BL_ERR_TIMEOUT = 3,
  BL_ERR_CANCELLED = 4,
  BL_ERR_INTERNAL = 5,
};

// Starts an in-process libtorrent EngineRuntime configured from environment
// defaults overlaid with optional JSON fields in `config_json` (may be NULL).
// On error, returns non-zero and writes a heap-allocated message to `*out_err`.
int32_t bl_engine_start(const char* config_json, bl_engine_t** out_engine, char** out_err);

// Signals the runtime to abort in-flight waits cleanly without blocking (NULL-safe).
void bl_engine_begin_stop(bl_engine_t* engine);

// Stops the runtime, joins background threads, and frees `engine` (NULL-safe).
void bl_engine_stop(bl_engine_t* engine);

// Adds a torrent by magnet URI or 40-char hex hash and writes status JSON to `*out_json`.
int32_t bl_engine_add(bl_engine_t* engine, const char* link, const char* title, char** out_json, char** out_err);

// Uploads raw `.torrent` bencoded bytes and writes status JSON to `*out_json`.
int32_t bl_engine_upload(bl_engine_t* engine, const uint8_t* torrent_bytes, size_t len, const char* title,
                         char** out_json, char** out_err);

// Fetches status JSON for `hash`, optionally waiting up to `wait_ms` for metadata.
// `cancel_flag` is an optional caller-owned byte polled with atomic relaxed load (`!= 0`).
int32_t bl_engine_get(bl_engine_t* engine, const char* hash, int64_t wait_ms, const uint8_t* cancel_flag,
                      char** out_json, char** out_err);

// Writes a JSON array of all held torrents' status objects to `*out_json`.
int32_t bl_engine_list(bl_engine_t* engine, char** out_json, char** out_err);

// Removes a torrent by info-hash from the session and persistent records.
int32_t bl_engine_remove(bl_engine_t* engine, const char* hash, char** out_err);

// Opens a streaming reader for 1-based `file_index` (single-file torrents map any index to 1).
// `wait_ms < 0` uses the default 90 s info wait. Outputs `*out_stream` and optional metadata.
int32_t bl_engine_open_stream(bl_engine_t* engine, const char* link_or_hash, int64_t file_index, int64_t first_offset,
                              int is_range, int64_t wait_ms, const uint8_t* cancel_flag, bl_stream_t** out_stream,
                              int64_t* out_file_size, char** out_file_path, char** out_err);

// Reads up to `len` bytes at `offset` into `buf`. Writes `0` at EOF with BL_OK.
// Polls `cancel_flag` (atomic relaxed load `!= 0`) every 250 ms and returns BL_ERR_CANCELLED on abort.
int32_t bl_engine_read_stream(bl_stream_t* stream, int64_t offset, uint8_t* buf, size_t len, const uint8_t* cancel_flag,
                              size_t* out_read, char** out_err);

// Closes a stream handle and releases its reader pins/window (NULL-safe).
void bl_engine_close_stream(bl_stream_t* stream);

// Writes health snapshot JSON to `*out_json`.
int32_t bl_engine_health(bl_engine_t* engine, char** out_json, char** out_err);

// Exports the raw `.torrent` bencoded bytes (preserving exact info_section SHA-1) for `hash`.
// If the torrent has no metadata yet, sets `*out_bytes = NULL`, `*out_len = 0` and returns BL_OK.
int32_t bl_engine_export_torrent(bl_engine_t* engine, const char* hash, uint8_t** out_bytes, size_t* out_len,
                                 char** out_err);

// Frees binary buffers allocated by `bl_engine_export_torrent` (NULL-safe).
void bl_bytes_free(uint8_t* bytes);

// Exports top connected non-private peers (seeders prioritized, capped at 30) as JSON array `[{"ip":...,"port":...}]`.
int32_t bl_engine_export_peers(bl_engine_t* engine, const char* hash, char** out_json, char** out_err);

// Connects a torrent to cached peers (`[{"ip":...,"port":...}]`); no-op on private torrents.
int32_t bl_engine_connect_peers(bl_engine_t* engine, const char* hash, const char* peers_json, char** out_err);

// Sets per-torrent max connections asynchronously for `hash`.
int32_t bl_engine_set_torrent_max_connections(bl_engine_t* engine, const char* hash, int32_t max_conns, char** out_err);

// Updates engine memory, connection, idle, and upload limits live from a JSON object.
int32_t bl_engine_update_limits(bl_engine_t* engine, const char* config_json, char** out_err);

enum bl_trim_mode {
  BL_TRIM_HEAP_ONLY = 0,
  BL_TRIM_EVICT_TO_LIMIT = 1,
  BL_TRIM_EVICT_PIECES = 2,
  BL_TRIM_DROP_IDLE_AND_EVICT = 3,
};

// Immediately evicts unkept pieces (and idle torrents when aggressive != 0).
// Returns 0 on success, -1 if no engine is running.
int bl_engine_trim_memory(int aggressive);

// Trims allocator heap and/or evicts pieces for a single engine instance according to `bl_trim_mode`.
int32_t bl_engine_trim_instance(bl_engine_t* engine, int32_t mode, char** out_err);

// Lock-free sum of payload bytes across all live in-memory storages.
int64_t bl_engine_payload_bytes(void);

// Frees any string returned via `out_json`, `out_file_path`, or `out_err` (NULL-safe).
void bl_string_free(char* s);

#ifdef __cplusplus
}
#endif
