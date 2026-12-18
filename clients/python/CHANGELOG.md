# Changelog

All notable changes to this package are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/).

## [Unreleased]

### Fixed

- An explicitly empty `api_key` now sends no `Authorization` header instead of reading
  `CARETLY_API_KEY`; only `api_key=None` reads the environment, as in the other clients.
- The API key is stripped of surrounding whitespace (such as a trailing newline).
- A request the HTTP client refuses to send because of an invalid header no longer copies the
  `httpx` error text, which quoted the `Authorization` header and so the API key, into the
  `APIConnectionError` message, its `__cause__` or its `__context__`.
- An API key with a control or non-ASCII character (such as a zero-width space pasted from a
  document) is rejected in the constructor with a `ValueError` that does not quote it.

## [0.1.0] - 2026-10-27

### Added

- `caretly.Client` (sync) and `caretly.AsyncClient` (asyncio), built on `httpx`.
- `render()` for a single ZPL body and `render_files()` for several files as
  `multipart/form-data`, with `format`, `page`, `dpmm`, `timings`, `idempotency_key` and
  `compress` (gzip) options; `render_pdf()` / `render_png()` shorthands.
- `RenderResult` with the content, content type, page counts, labels billed, rate limit
  and `Server-Timing`, plus `save()`.
- `health()`.
- Typed errors per status (`BadRequestError`, `AuthenticationError`,
  `PaymentRequiredError`, `PayloadTooLargeError`, `UnsupportedEncodingError`,
  `RateLimitError`, `OverloadedError`, `APIError`) and `APIConnectionError` /
  `APITimeoutError`.
- Automatic retries for 429, 503 and connection errors, honouring `Retry-After`, with a
  generated `Idempotency-Key` so retries are not billed twice. Timeouts are not retried.

[0.1.0]: https://github.com/jaapieaapie1/zpl/tree/main/clients/python
