# Bound IPPS resource admission

---
status: accepted
---

A Server limits concurrent accepted IPPS connections to 16 before TLS handshakes. It reserves up to 256 MiB of aggregate request body bytes across current requests and up to 128 MiB of aggregate pending multi-step print job document capacity; the existing 64 MiB per-document/request limit is unchanged. At capacity, excess connections close, HTTP requests return 503, and pending document admission returns IPP NotAcceptingJobs. Reservations are released when request processing ends; pending document capacity is released on cancellation, completion, expiry, or shutdown. These are admission bounds, not a claim about total process memory (TLS and printer adapter processing allocate additional memory). No wire format, ports, or persisted settings change.
