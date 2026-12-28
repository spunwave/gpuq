# Lease API

For programs that want to talk to gpuq directly. If you only need to wrap a command, use
`gpuq run` instead (see `integrations.md`).

The API listens on `127.0.0.1:9390` (`[api]` in the config). One idea: **a lease lives exactly as
long as its HTTP connection.** Open a request, wait for `granted`, do your work, close the
connection to release. If your process dies, the connection drops and gpuq frees the card.
There is no release call and nothing to clean up.

## Authentication

Every route but `/healthz` refuses (`403`) a `Host` header that does not name the daemon: on
loopback any loopback name or address, on a specific address that address, on a wildcard bind
any name. Read-only `GET` routes (`/status`, `/procs`, `/desktop`) need nothing more on
loopback; on a non-loopback bind they need the token too. Every mutating route
(`POST /lease`, `/release`, `/hold`, `/reload`, `/desktop/release`, `/desktop/restore`)
requires:

- `Authorization: Bearer <token>`. `docs/config.md` ("The API token") says where the daemon
  takes it from; the `gpuq` CLI finds it the same way, so a client of the same user (or one
  that can read `[api] token_file`) needs nothing. Other clients pass `GPUQ_TOKEN` or read
  the token file.
- `Content-Type: application/json` (a charset parameter is allowed), so no browser can send
  one without a CORS preflight, which gpuq never answers.
- No `Origin` header, or exactly `Origin: http://<Host>`.

A duplicated `Host`, `Origin` or `Authorization` header is refused. Missing or wrong tokens
get `401`, a bad `Host` or `Origin` `403`, any other `Content-Type` `415`, all before the body
is read.

## POST /lease

Body: a JSON object (at most 64 KiB). Every field is optional.

| Field | Default | Meaning |
|---|---|---|
| `class` | `"batch"` | Priority class from `[classes]`. |
| `vram` | whole card | `"8G"`, `"3000M"`, `"512"` (MiB) or `"all"`. Wins over `vram_mib`. |
| `vram_mib` | whole card | Integer MiB; `-1` = whole card. |
| `yieldable` | `false` | If true, gpuq may ask you to give the card back. |
| `name` | none | Shown in `gpuq status`. |
| `pid` | none | Your process id, shown in status. |
| `card` | any card with room | A card name from `gpuq status`; `"any"` for the first card with room; `"all"` for every card at once; a comma list such as `"gpu0,gpu1"` for those cards at once; `"primary"` for the first card. Missing or `null`: any card with room, or the primary card when no card has `visible_devices`. With `resume_id`, the lease is re-adopted on the cards it was granted, if they are free again. |
| `cards` | none | A list of card names, all held at once: `["gpu0", "gpu1"]`. Same as a comma list in `card`. |
| `card_count` | none | A number of cards, all held at once, any that have room (like `"any"`, for several). |
| `resume_id` | none | Re-adopt a lease you held before (for example after losing the connection or across a gpuq restart) under the same id: the `id` of its `granted` event, with `resume_token`. Only for a short window (at least 5 s, or `resume_grace_s` if longer) after the lease ends or gpuq restarts. If the cards are busy again, the lease waits in the queue; the class's `deny` applies as to a new request. Refused when the lease was revoked (`gpuq release` or evicted; 409, `"code": "resume_revoked"`), when its id is unknown, expired or comes without its token (400, `"code": "resume_unknown"`), or while it is still active (409, `"code": "lease_active"`). |
| `resume_token` | none | The `resume_token` of the lease's `granted` event. The id alone shows in `/status` and the history; the token is only ever sent to the lease's own client. |

Use at most one of `card`, `cards` and `card_count`. `vram` applies to each card of the lease.

A lease on several cards is granted all at once or not at all. While it waits it holds
nothing, so two leases can never wait for each other. Leases of a lower class, and later
leases of the same class, are not served on its cards before it: each card it needs is kept
for it as soon as its current holders leave. More important leases still go first. If something more important needs any one of its cards,
a yieldable multi-card lease is asked to yield, as a single-card one would be.

Errors come back as plain HTTP 400 with a JSON body, for example
`{"error": "unknown class 'x'; known: realtime, llm, interactive, background, batch"}`. An
unknown card is `{"error": "unknown card 'x'; known: gpu0, gpu1"}`. A VRAM size larger than a
selected card's usable total (its total minus `margin_mib`) is refused the same way. `"any"`
and `card_count` are refused when not enough cards can be steered, that is, have an env (with
several cards). A lease on several cards is refused when one of them has no env, when a card
is listed twice, and when two cards of different vendors set the same variable (see
`config.md`).

On success the answer is `200` with `Content-Type: application/x-ndjson`, chunked, one JSON
object per line:

| Event | When |
|---|---|
| `{"event":"queued"}` | Immediately. |
| `{"event":"ping"}` | Every 15 s while queued and while holding. Ignore it. |
| `{"event":"granted","id":"...","resume_token":"...","card":"gpu0","cards":["gpu0"],"env":{},"yield_signal":"SIGUSR1"}` | Once, when the cards are yours. `id` names the lease (in status, `gpuq release`, and as `resume_id`); `resume_token` is the secret that proves the lease is yours when you re-adopt it: keep it to yourself. `cards` lists the cards you got, in grant order; `card` is the same names joined with commas (just the name for one card, never `any`). `env` is an object of variables that point your program at them, for example `{"CUDA_VISIBLE_DEVICES":"1"}` or, for two cards, `{"CUDA_VISIBLE_DEVICES":"GPU-a,GPU-b"}`; empty when the cards have none. `yield_signal` is gpuq's configured `[run] yield_signal`, for clients that pass yields on as a signal. |
| `{"event":"yield"}` | At most once, only for yieldable leases, when something more important is waiting. |
| `{"event":"denied","error":"..."}` | The request was refused after all (a holder's `deny` arrived meanwhile); the stream closes. Usually a refusal is a 409 answer instead. |
| `{"event":"revoked"}` | Someone ended the lease with `gpuq release` (`POST /release`) or evicted it. The card is no longer yours; the stream then closes. Do not reconnect with `resume_id`: a revoked id is refused. `gpuq run` sends the job its yield signal (SIGTERM if not yieldable). |

Apart from `revoked`, there is no terminal event. The stream just stays open.

- Close while queued: you leave the queue.
- Close after `granted`: the lease is released.
- On `yield`: save state, stop using the card, close the connection. gpuq does not kill you.
  A yieldable lease that ignores the request keeps the card; the waiter keeps waiting.
- Dead clients are noticed at once when the socket closes. A peer that vanishes without
  closing is noticed by a failed ping write or the TCP timeout (about two ping intervals).
- If your connection drops but you are still working, reconnect with `resume_id` and
  `resume_token` from your `granted` event, within the short resume window. `gpuq run` does
  this every 2 s. Until the resume is granted, gpuq does not count your lease: if its cards
  were given to someone else in the meantime (or after a restart, before you came back), the
  resumed lease waits in the queue like any other, while your process may still be using the
  card next to the new holder. Free the card or pause while you wait for `granted` again if
  that matters.
- gpuq keeps resume tokens in a file (mode `0600`) next to `[api] holds_file`, so they
  survive a restart. Without a state dir (no `holds_file`, `XDG_STATE_HOME` or `HOME`) it
  cannot check them after a restart: for one resume window after it starts, it takes the
  resume of a lease it does not know on trust.

## Other routes

| Route | Answer |
|---|---|
| `GET /status` | JSON: arbiter state, leases, queue, `cards` (one entry per card: `name`, `device`, `state`, `llm`, `vram`), `llm_cards` (the cards the LLM holds now) and `backend` (`kind`, `models` with `state`). The top-level `state`, `device` and `vram` are the primary card's. Each lease has `card` (names joined with commas) and `cards`; each queue entry has a `card`: a name, a comma list, `any`, or `any N` for N cards. |
| `GET /healthz` | `ok` |
| `POST /release` | `{"id": "<lease id or name>"}`: end that lease (its client gets `revoked`), or drop a queued job by name. With a running and a queued job of the same name, the running one ends and the queued one stays. `{"queued": NAME}` (0.6.1 and later; older daemons answer 400): drop the queued job NAME and never end a lease, 404 when none is queued. `{"ok": true, "message": ...}`, or 404 with `error`. `{"owner": NAME}`: end NAME's hold (or its lease); nothing held is also `ok`. |
| `POST /hold` | A lease the daemon holds itself: the `/lease` fields (`class`, `name` = the owner, `vram`, card fields) and optionally `pid`. With `pid`, it lasts exactly as long as that process (watched by pidfd); without, until `POST /release {"owner"}`. Answers within about 2 s: `{"ok": true, "state": "granted"|"queued", "why", "new", "hold"}`; asking again for the same owner and class is harmless (`"new": false`). 409 when refused (`"denied": true` for a holder's `deny`). |
| `POST /reload` | Re-read the config file (same as SIGHUP). Classes, `[class.*]` rules and the scheduling settings of `[llm]` apply at once; the message names changed sections that need a restart. 409 with `error` when the new file is invalid (the running config stays). |
| `GET /procs` | On demand only: for each card, the processes with VRAM on it (`pid`, `comm`, `cmdline`, `vram_mib`, ...) and `lease`: the lease (`id class/name`) whose `pid` is the process or one of its ancestors, or null. Without `[api] procs_elevate` gpuq sees only its own user's processes. |

### Status JSON

`GET /status` (and `gpuq status --json`) carries `"schema": 1` and `"version"`. Fields are only
added within a schema; a field that changes meaning or goes away bumps `schema`. Scripts should
read it instead of parsing `gpuq status` text. Besides the fields above: leases have `id`,
`class`, `name` (the label), `vram`, `yieldable`, `yield_requested`, `age_s`, `pid`; queue
entries have `kind` (`job`/`llm`), `class`, `name`, `wait_s`, `why`, `max_wait_s` and `overdue`;
`holds` lists the holds (`owner`, `class`, `pid`, `cmd`, `since`, `lease` once granted);
`wait_stats` (per class: `count`, `total_s`, `max_s`, `last_s`, `over_max_wait`) is present only
with `[api] wait_stats = true`.

`watch`, present when `[[watch]]` is configured, lists for each rule `name`, `class`, `running`,
`released` (its hold ended while the program still runs) and, while such a program is seen,
`stop_if` (`"running"` or `"not stopped"`). It carries no pattern, pid or command line.

Unknown path: 404. Wrong method: 405. Arbiter stopped: 503.

## curl

```sh
export GPUQ_TOKEN=$(cat ~/.local/state/gpuq/api-token)   # or your [api] token_file

# Wait for the card, hold it until Ctrl-C
curl -N -X POST http://127.0.0.1:9390/lease \
  -H "Authorization: Bearer $GPUQ_TOKEN" -H 'Content-Type: application/json' \
  -d '{"class":"batch","vram":"8G","yieldable":true,"name":"my-job"}'
# {"event":"queued"}
# {"event":"granted","id":"L3f2a1-3","card":"gpu0","cards":["gpu0"],"env":{},"yield_signal":"SIGUSR1"}
# {"event":"ping"}
# {"event":"yield"}        <- something more important wants the card

# Two cards at once, 12 GiB on each
curl -N -X POST http://127.0.0.1:9390/lease \
  -H "Authorization: Bearer $GPUQ_TOKEN" -H 'Content-Type: application/json' \
  -d '{"class":"batch","vram":"12G","cards":["gpu0","gpu1"],"name":"train"}'
# {"event":"granted","id":"L3f2a1-4","card":"gpu0,gpu1","cards":["gpu0","gpu1"],
#  "env":{"CUDA_VISIBLE_DEVICES":"GPU-a,GPU-b"},"yield_signal":"SIGUSR1"}

# Read-only routes need no token on loopback (add the header on a non-loopback bind)
curl -s http://127.0.0.1:9390/status

# End a lease or drop a queued job
curl -s -X POST http://127.0.0.1:9390/release \
  -H "Authorization: Bearer $GPUQ_TOKEN" -H 'Content-Type: application/json' \
  -d '{"id":"my-job"}'

# Drop the queued job only, even when a running one has the same name
curl -s -X POST http://127.0.0.1:9390/release \
  -H "Authorization: Bearer $GPUQ_TOKEN" -H 'Content-Type: application/json' \
  -d '{"queued":"my-job"}'
```

`-N` turns off curl's output buffering, so you see events as they happen.

## Python client

Standard library only. It waits for the card, runs work in steps, and stops cleanly when asked to
yield.

```python
import http.client, json, os, threading

def run_with_lease(work_step, body):
    conn = http.client.HTTPConnection("127.0.0.1", 9390)
    headers = {
        "Content-Type": "application/json",
        "Authorization": "Bearer " + os.environ["GPUQ_TOKEN"],
    }
    conn.request("POST", "/lease", json.dumps(body), headers)
    resp = conn.getresponse()                  # headers arrive immediately
    granted, yield_now = threading.Event(), threading.Event()

    def reader():
        for line in resp:                      # one JSON object per line
            event = json.loads(line)["event"]
            if event == "granted": granted.set()
            elif event == "yield": yield_now.set()
    threading.Thread(target=reader, daemon=True).start()

    granted.wait()
    while not yield_now.is_set() and work_step():   # work_step() returns False when done
        pass
    conn.close()                               # releases the lease
    return not yield_now.is_set()              # False: asked to yield, work is unfinished

# run_with_lease(train_one_step, {"class": "batch", "vram": "8G", "yieldable": True})
```

If `work_step` is long, check `yield_now` inside it and checkpoint before returning. On a
`False` result, call `run_with_lease` again to queue for the next turn.
