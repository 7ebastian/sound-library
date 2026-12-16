# sl-worker protocol, version 1

The embedding worker is a local Python process that holds one pinned CLAP2-Small checkpoint and answers requests on a Unix domain socket. This file is the contract for the Rust client. `sl_worker/server.py` is the reference server and `sl_worker/client.py` is a reference client of about 100 lines.

## Model facts the client can rely on

| Field | Value |
|---|---|
| `model` | `laion/clap2-small-audioxl-s1B` (Apache-2.0), loaded through OpenCLIP |
| Pinned revision | `c36ea6e8f98edc0e2ae847c6cf534f72655337d0` |
| `checkpoint_sha256` | sha256 of `open_clip_model.safetensors`: `5cf19eefa2d65686851b5f0ae81d22b5918ff6eb9479fa35f762669cca1eab5c` |
| `dim` | 512 |
| `sample_rate` | 32000 Hz, mono |
| `max_seconds` | 30 (960000 frames). Longer clips are rejected. |
| Minimum clip | 1 frame. Clips shorter than 1024 frames are zero-padded to one analysis window by the model front end. |

The audio and the text tower are loaded from that single weights file, and the worker refuses to start if the file hash differs from the pin. Every successful response repeats `model`, `checkpoint_sha256` and `dim`, so a shard can compare them on each call. Read all of these values from `info` at run time; the table shows what version 1 with this checkpoint returns.

## Transport

- Unix domain stream socket. Default path `~/Library/Caches/sound-library/worker.sock`, overridable with `--socket`. The path must be at most 103 bytes (macOS `AF_UNIX` limit).
- The socket file has mode `0600`. The default parent folder is set to `0700`.
- A lock file `<socket>.lock` is held for the life of the process, so one socket path has at most one worker. A second worker started on the same path exits with code 3 and leaves the first untouched.
- The socket file appears only after the model is loaded and self-checked. A successful `connect()` therefore means the worker is ready. The worker also prints one JSON line `{"event":"ready", ...}` on stdout at that moment, and `{"event":"exit","reason":...}` when it stops. Logs go to stderr.
- A connection carries any number of request/response pairs, strictly in order: send one request, read one response. Several connections may be open at once; inference runs one request at a time.

## Message framing

Requests and responses use the same frame:

```
u32 little-endian   header_len        (1 .. 4194304)
header_len bytes    header            UTF-8 JSON object
payload_bytes bytes payload           raw bytes; length given by header["payload_bytes"], 0 if the key is absent
```

Limits: header at most 4 MiB, payload at most 512 MiB, at most 4096 texts or clips per request. Unknown header keys are ignored in both directions, and a client must ignore response keys it does not know.

## Requests

### `info`

```json
{"op":"info"}
```

No payload. Returns the metadata with `count` 0.

### `embed_text`

```json
{"op":"embed_text","texts":["Water splashes onto rocks.","Bubbles rise underwater."]}
```

No payload. `texts` is an array of non-empty strings, and an empty array is valid and returns `count` 0. The text context is 256 tokens and longer text is truncated by the tokenizer. Text is embedded as written, with two changes that follow the model card: leading and trailing whitespace is stripped, and a text written entirely in capitals with three or more words is lowercased, because the tokenizer is case-sensitive. Short affirmative sentences in normal case work best, and the model is weak on negation.

### `embed_audio`

```json
{"op":"embed_audio","sample_rate":32000,"lengths":[320000,64000],"payload_bytes":1536000}
```

Payload: the clips concatenated in order, mono, 32-bit float little-endian, nominal range -1 to 1. `lengths` gives the frame count of each clip, so `payload_bytes` must equal `4 * sum(lengths)`. Each length must be between 1 and 960000. `sample_rate` must equal the worker's `sample_rate`; the worker never resamples. Samples must be finite. The worker batches clips internally by length and returns vectors in request order. A clip's vector does not depend on the other clips in the request.

### `shutdown`

```json
{"op":"shutdown"}
```

No payload. The worker replies with the metadata (`count` 0), then closes every connection, removes the socket and the lock file and exits with code 0.

## Responses

### Success

```json
{"ok":true,"dim":512,"count":2,"model":"laion/clap2-small-audioxl-s1B",
 "checkpoint_sha256":"5cf19eef…","device":"mps","sample_rate":32000,"max_seconds":30,
 "payload_bytes":4096}
```

Payload: `count * dim` 32-bit floats, little-endian, row-major, one L2-normalised vector per input in request order. `payload_bytes` is always present and equals `count * dim * 4`. `device` is `"mps"` or `"cpu"` and names the backend that produced this response.

`info` adds these keys: `protocol` (1), `worker_version`, `revision`, `max_frames`, `pid`, `idle_seconds`, and `stats` with `uptime_seconds`, `requests`, `rss_peak_bytes`, `batch_clips`, `torch_threads`, and on MPS `mps_driver_bytes`. If the worker fell back from MPS to CPU, `stats.device_fallback_reason` says why.

### Error

```json
{"ok":false,"error":"embed_audio: sample_rate must be 32000, got 48000","payload_bytes":0}
```

There are two classes of error.

- **Request errors** (wrong sample rate, length mismatch, clip too long, empty text, unknown op, unexpected payload, internal model error). The full request was read, so the connection stays in sync and can be used for the next request.
- **Protocol errors** (header length 0 or over the limit, header that is not a UTF-8 JSON object, invalid or oversized `payload_bytes`, connection closed mid-message). The worker sends one error whose text starts with `protocol error:` when it still can, then closes that connection. Other connections are unaffected.

## Lifetime

- `--idle-seconds N` (default 900): when no request has been in flight for N seconds, the worker closes, removes the socket and lock file and exits with code 0. An open connection without requests does not keep it alive. `0` disables the timer.
- `SIGTERM` and `SIGINT` do the same clean exit.
- Exit codes: 0 clean stop, 2 usage or missing model folder, 3 another worker owns the socket, 4 model load or checkpoint verification failed.
- A client that finds no socket, or gets `ECONNREFUSED`, starts `worker/run-worker.sh` and retries `connect()` until it succeeds or the child exits. A leftover socket file from a crashed worker is replaced by the next worker to start.

## Device

`--device auto` (default) uses MPS when it is available and passes a self-check at load, and CPU otherwise. `--device cpu` and `--device mps` force a choice, and `mps` still falls back to CPU if MPS cannot run. If MPS fails during a request, the worker moves the model to CPU, repeats that request and stays on CPU. CPU and MPS vectors for the same clip are close and are different floats, so the client reads `device` from each response instead of assuming it.

## Storage and network

`run-worker.sh` places the venv, uv cache, bytecode, and model folder under the OS cache directory by default (or `$SL_CACHE_ROOT` when pointed at an external drive). The model folder is `$HF_HOME/sl-worker/laion--clap2-small-audioxl-s1B/<revision>/` and holds plain files, avoiding symlinked hub caches so external exFAT drives work cleanly. The first start downloads four files (about 417 MB) from Hugging Face. Once the weights are verified on disk the process sets `HF_HUB_OFFLINE=1` before importing model code, and `--offline` or `HF_HUB_OFFLINE=1` forbids network access. Audio and text stay strictly local.

## Fake mode

`--fake` serves the same protocol with a deterministic numpy embedder and no model (`model` is `fake/sl-worker-test`). It exists for client tests and its vectors carry no meaning.
