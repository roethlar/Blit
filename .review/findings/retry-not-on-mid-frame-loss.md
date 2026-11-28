# retry-not-on-mid-frame-loss: a connection that ends in the middle of a message is not tried again

**Severity**: MEDIUM
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — met by a fixing agent, 2026-11-27/28; for the next openreview once fixed.

## Evidence
A connection closed in the middle of a message is, beneath the transport, an error of no kind ("bytes remaining on stream"), so `--retry` does not act on it, on any route — while the same loss between two messages is retried. Measured twice by fixing agents (a relay that cuts mid-frame: three runs in six ended exit 1 with no rerun), 2026-11-28

## Intake
Admitted.

## The fix to be made
The loss is told by a structured fact where the transport gives one — never by the words — and tried again like any other lost connection; if the transport gives none, that is said here and the owner asked whether to widen what `--retry` retries.

## Measured again, and not fixed (2026-11-28)
An agent cut connections inside a frame and right after one, on every route, three runs each: inside a frame never retried (exit 1, no rerun); right after a frame always (exit 0, one rerun). What each layer gives, read from the sources of the versions the lock file names (tokio-util 0.7.19, h2 0.4.20, hyper 1.11.0, tonic 0.14.6): tokio-util's `decode_eof` returns an I/O error of kind `Other` whose words are "bytes remaining on stream", with no system error beneath; h2 keeps the kind and the words (`proto::Error::Io(Other, …)`), and its error has no reason, no reset, no go-away; hyper wraps it as a body error for which every predicate it offers is false; tonic answers `Unknown`. Between frames h2 itself gives `BrokenPipe`, which is retried. So only the words tell this loss apart, and nothing here decides from words (D-2026-11-24-1).

## For the owner
(a) try again on any I/O error of no kind that the HTTP/2 layer reports — structured, and wider than this one case; (b) have blit watch its own connections and record "ended inside a frame" itself — exact, and more code on every connection; (c) leave it, and say in the manual that a connection cut in the middle of a message is not tried again. The agent recommends (a) if the wider net is accepted, else (c).

## Known gaps
- Not fixed.
