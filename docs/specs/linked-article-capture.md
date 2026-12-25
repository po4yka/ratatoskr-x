# Linked article capture

How links in synchronized X posts are handed to the Extractor, and how the resulting document is attached to
every post that links to it. Posts from [explicit-capture](explicit-capture.md) hand over no links.

## Which links are captured

- Only the expanded links that the provider supplied are considered, and only `http` and `https`.
- These links are skipped: links to `x.com`, `twitter.com`, `t.co` and their subdomains, malformed links, links
  with user information, with whitespace or control characters, with an IPv6 or non-ASCII host, and links longer
  than 2048 characters.
- The post is preserved whether or not a link can be captured.
- Links are compared in a canonical form: scheme and host in lowercase, no default port, no fragment, `/` for an
  empty path, sorted query parameters, and without `utm_*`, `fbclid`, `gclid` and empty query components.

## One capture for each account and link

- The key is the account and the canonical link. Each key has one capture and one
  `content.capture.requested.v1` command. Every post with that link refers to the same capture.
- The capture, the links to its posts and the outbox row of the command commit together, or none of them does.
- The [outbox relay](outbox-relay.md) publishes only committed rows. A retry uses the same operation and the
  same idempotency key.

## Extractor result

- The command carries the correlation `article_capture:<id>`. The report arrives through the durable
  `ratatoskr_x_extractor_reports`.
- The report decides by its status. It counts only when the producer is `ratatoskr-extractor`, the correlation and
  operation are known, and the tenant is the owner of the capture.
- `succeeded` and `partially_succeeded` make the capture `completed`, with the document id and the BlobRef of the
  result `content.document`. The Document IR blob must belong to `ratatoskr-extractor`. Every linked post reads the
  result from the capture.
- `failed` and `cancelled` make the capture `failed`. The service does not ask for that link again.
- Only a `requested` capture changes. A redelivery or a later report changes nothing.
- A report that is not about a capture of this service is skipped. A malformed report of the Extractor, or a success
  without a valid document, is terminated and attaches nothing.

Tests: `crates/x-sync/tests/article_capture.rs`, `services/x/tests/extractor_reports.rs`.
