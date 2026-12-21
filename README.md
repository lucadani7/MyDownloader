# MyDownloader

[![CI](https://github.com/lucadani7/MyDownloader/actions/workflows/ci.yml/badge.svg)](https://github.com/lucadani7/MyDownloader/actions/workflows/ci.yml)

Downloads the files found at a URL over HTTP, follows links to a chosen depth, and picks up
where it left off when interrupted. Written in Rust, with a command-line tool and a small
desktop app.

- **Any URL**: a single file, or a web page together with the files it links to.
- **Depth control**: follow links 0, 1, 2... levels from the start URL.
- **Resumable**: an interrupted file continues from the last byte received (HTTP `Range`), and an
  interrupted crawl continues from the last finished URL.
- **Parallel**: several downloads at once, with a progress bar per file.

## Build

You need a recent stable Rust toolchain ([rustup.rs](https://rustup.rs)).

```
cargo build --release                      # command-line tool
cargo build --release --features gui       # also builds the desktop app
```

## Command line

```
cargo run --release -- <URL> [options]
```

| Option | Default | Meaning |
|---|---|---|
| `-o, --out <DIR>` | `downloads` | Where files are saved |
| `-d, --depth <N>` | `1` | Link levels to follow (`0` = only the given URL) |
| `-j, --jobs <N>` | `4` | Simultaneous downloads |
| `--any-host` | off | Also follow links found on pages of other hosts |
| `--fresh` | off | Ignore saved progress and start over |
| `--retries <N>` | `3` | Retries for temporary errors (5xx, 429, dropped connection) |
| `--delay-ms <MS>` | `0` | Minimum pause between two requests to the same host |
| `--ignore-robots` | off | Do not read `robots.txt` |
| `--include <REGEX>` | none | Only follow and download URLs that match (repeatable) |
| `--exclude <REGEX>` | none | Skip URLs that match (repeatable) |
| `--max-size <SIZE>` | none | Skip files larger than this, e.g. `500K`, `20M`, `1G` |
| `-c, --connections <N>` | `1` | Fetch big files over N connections at once |
| `--limit-rate <SIZE>` | none | Cap the total download speed per second, e.g. `500K`, `2M` |
| `--sync` | off | Update an earlier download: ask the server about each file, fetch only what changed |
| `--sha256 <HEX>` | none | The SHA-256 the file at the URL must have; a file that does not match is deleted |
| `--checksums <FILE_OR_URL>` | none | A `SHA256SUMS` list: every downloaded file named in it is checked, and deleted if it does not match |
| `--rewrite-links` | off | When done, point the links in the saved pages at the saved files (offline browsing) |
| `--verify` | off | Check the saved files in `-o` against their recorded SHA-256, then exit (no URL needed) |
| `--engine <NAME>` | `reqwest` | HTTP client: `reqwest` (library) or `native` (our own HTTP/1.1 client) |

Examples:

```
# one file
cargo run --release -- https://example.com/big.zip -d 0 -o ~/Downloads/t

# a page and everything it links to
cargo run --release -- https://books.toscrape.com/ -d 1 -j 4 -o /tmp/books
```

Press Ctrl+C at any time, then run the **same command** again to resume. The exit code is `0` on
success, `1` if some downloads failed, and `130` if the run was interrupted.

### Depth

The start URL is level 0. With `-d 1` the files it links to are downloaded as well; with `-d 2`
the links found inside the HTML pages from level 1 are followed too, and so on. Links are
taken from `href` and `src` attributes (`a`, `area`, `link`, `img`, `script`, `source`, `video`,
`audio`, `iframe`, `embed`, `track`), from `poster` and `srcset`, from `<meta http-equiv="refresh">`,
and from `url(...)` and `@import` in `<style>` blocks, `style` attributes and style sheets (a `.css`
file is followed like a page, so its images and fonts are downloaded too). A `<base href>` changes
what relative links mean, and is honored. By default pages are only *expanded* (searched for further links) on the
start host; files they link to are downloaded wherever they live. `--any-host` lifts that limit.

### Where files go

Files are saved as `<out>/<host>/<path of the URL>`. A URL ending in `/` is saved as
`index.html`. When a URL has a query string, a short hash of it is added to the file name
(`page.html?id=2` becomes `page-1a2b3c4d.html`), so different queries do not overwrite each other. If two different URLs would end up with the same
file name (`/a~b.txt` and `/a_b.txt`, because unusual characters become `_`), the first keeps the
plain name, the other gets a short tag from its URL (`a_b-1f2e3d4c.txt`), and a note says so. `/` and
`/index.html` are the same file and are downloaded once.

## Desktop app

```
cargo run --release --features gui --bin mydownloader-gui
```

Enter a URL, pick the folder with **Browse**, choose depth and parallelism, then press
**Start / Resume**. **Pause** stops the crawl; **Start / Resume** on the same URL and folder
continues it. Under **Speed, politeness and filters** you can set the connections per file, a speed limit such as `2M`, the number of retries, a pause between requests,
whether `robots.txt` is honored, include/exclude patterns (one regular expression per line) and a
largest file size such as `20M`; they work as described in [Being polite to servers](#being-polite-to-servers).
The app remembers its settings between launches (in the system config folder,
as `MyDownloader/settings.json`).

### Faster downloads

With `-c 4` a big file is fetched over four connections at once. First a `HEAD` request asks for the
size and whether the server accepts byte ranges; the file is then cut into equal segments, and every
segment is requested with its own `Range: bytes=START-END` and written at its place in `<name>.part`.
It is used only when it can work, and otherwise the file is fetched over one connection as usual:

- the server must send `Accept-Ranges: bytes` and a `Content-Length`. If it refuses `HEAD` (405, 501...),
  a `GET` with `Range: bytes=0-0` asks the same question: a `206` with `Content-Range: bytes 0-0/TOTAL`
  gives the size and shows that ranges work;
- the file must be at least two segments long (a segment is at least 1 MiB);
- if a server answers a range request with the whole file, the download starts over the plain way.

Resuming is per segment. How much of each segment is safely on disk is kept in
`<name>.part.segs`, so after Ctrl+C or a crash only the missing parts are requested. The saved state is
used only if the file still has the same size and validator (a strong `ETag`, else `Last-Modified`).
A saved segmented download is continued even if you later run without `-c`.

`--limit-rate 2M` caps the **total** speed with a token bucket, however many downloads and connections
run at once. It also works with a single connection. More connections are not always kinder to a server:
the default stays at one.

### Being polite to servers

- **Retries.** A request that fails with `408`, `425`, `429`, `500`, `502`, `503`, `504` or a dropped
  connection is repeated after about 0.5 s, 1 s, 2 s... (up to `--retries` times, at most 30 s apart).
  Each pause is spread randomly by ±20%, so downloads that failed together do not come back together.
  If the server sends `Retry-After`, that pause is used instead, exactly (also capped at 30 s). A retry after a
  dropped connection continues from the bytes already received. `404`, `403` and the like are final.
- **`robots.txt`.** Read once per site and honored: the group for `MyDownloader` wins over `*`,
  the longest matching rule decides, `*` and `$` work in patterns, and `Crawl-delay` is respected
  (up to 30 s). A missing file (4xx) means no restrictions; an unreadable one (5xx, network error)
  forbids everything for that run. Forbidden URLs are reported as `skipped` and counted as *excluded*.
- **Pacing.** `--delay-ms 500` keeps at least half a second between two requests to the same host,
  however many downloads run in parallel.
- **Filters.** Patterns are regular expressions tested against the whole URL. `--exclude` wins over
  `--include`. The start URL is always fetched, and HTML pages are only expanded if they pass the
  filters too, so a pattern like `--include '\.pdf$'` would not follow any page: use something like
  `--include '(\.pdf|/)$'`. `--max-size` relies on the `Content-Length` the server announces.
  Changing filters is not noticed by a saved crawl: use `--fresh` to apply new ones.

```
cargo run --release -- https://example.com/docs/ -d 2 --delay-ms 500 --exclude '/old/' --max-size 50M
```

## Keeping a copy up to date, and checking it

Every file the crawler saves is recorded in `<out>/.mydownloader-files.jsonl`: where it came from,
its size and **SHA-256**, the `ETag` and `Last-Modified` the server sent, and (for pages) the links
found in it.

```
mydownloader --verify -o downloads                 # re-hash everything, list CHANGED / MISSING files
mydownloader -d 0 --sha256 <64 hex digits> https://example.com/file.iso
mydownloader --checksums https://example.com/SHA256SUMS -d 1 https://example.com/downloads/
mydownloader --sync -d 2 -o downloads https://example.com/
mydownloader --rewrite-links -d 2 https://example.com/
```

- `--verify` exits with 1 if any file changed or is gone.
- `--sha256` is checked after the download; on a mismatch the file is deleted and the run fails. It
  applies to the first URL only, so it is meant for single files (`-d 0`).
- `--checksums` takes a list in the format of the `sha256sum` tool (`HASH  name`, `HASH *name`, or
  `SHA256 (name) = HASH`; `#` starts a comment), from a file or an `http(s)` URL. A downloaded file
  is matched by the end of its URL path (`ubuntu.iso` fits `/pub/ubuntu.iso`, `tool/app.tar.gz` only
  a path ending in those two parts; the longest entry wins) and checked at any depth. Files with no
  entry are not checked, a mismatch deletes the file, and a malformed line is an error.
- `--sync` repeats the crawl, but for every file we already have it sends `If-None-Match` and
  `If-Modified-Since`. A `304 Not Modified` costs a few hundred bytes instead of the whole file, and
  the links of a page that did not change are still followed (they are kept in the manifest). Files
  that changed are downloaded again; files from servers that send neither validator are downloaded
  again too, and counted as unchanged if the bytes turn out identical. Files that disappeared from
  the server are left on disk. With `-c` above 1 the question is one conditional `HEAD` (or a one-byte
  ranged `GET`): on `304` nothing else is sent, and a changed file is downloaded in segments.
- `--rewrite-links` runs after a completed crawl. A link that points to a downloaded file becomes
  a relative path (`../img/a.png`); everything else stays as it was. It rewrites `href`, `src`,
  `poster`, `srcset`, the target of a refresh `<meta>`, and `url(...)` / `@import` in `<style>` blocks,
  `style` attributes and downloaded `.css` files. A page with a `<base href>` loses that tag, and its
  links that are not local files are written out in full, so they still point where they did. Pages
  that are not UTF-8 are left alone. The manifest remembers the hash of the rewritten file, so
  `--verify` still passes.

In the desktop app these are under *Speed, politeness and filters*: "Update an earlier download",
"Make links work offline when done", the expected SHA-256 box, the checksums list (a file or URL), and the **Check saved files** button.

## Two HTTP clients

Everything above the network goes through `src/http.rs`, which is one client type with two engines:

- `reqwest` (default): the well-known library.
- `native`: an HTTP/1.1 client written from scratch in `src/native.rs` on top of `TcpStream` and
  `tokio-rustls`. It writes the request by hand, parses the status line and headers, and finds the
  end of the body the way RFC 9112 says (`Content-Length`, `Transfer-Encoding: chunked`, or the
  connection closing). It follows redirects, keeps connections alive in a small per-host pool,
  times out stalled reads, and treats a body that ends early as an error, which is what resuming
  depends on. No HTTP/2, no proxy support, no compression.

```
mydownloader --engine native https://example.com/file.bin
```

If a server answers in a way the native client rejects (a header line over 16 KiB, a chunk size
written oddly, a TLS failure), the request is repeated with `reqwest`, that site is served by
`reqwest` from then on, and the user sees a note (`note: ...` on the command line, `Note: ...` in the
GUI log). Network failures and timeouts do not trigger this. The same happens, for every request, when
a proxy is configured (`HTTPS_PROXY`, `HTTP_PROXY` or `ALL_PROXY`): the native client cannot talk to a
proxy, so `reqwest` does the work and a note says so at the start.

In the desktop app it is the checkbox "Use the built-in HTTP client" under *Speed, politeness and filters*.

The whole test suite runs against either engine:

```
cargo test
MYDOWNLOADER_ENGINE=native cargo test
cargo test --release --test native -- --ignored --nocapture   # speed comparison on localhost
```

## How resuming works

**Single file.** The download is written to `<name>.part`, and the server's `ETag` (or
`Last-Modified`) is kept in `<name>.part.meta`. On the next run the request carries
`Range: bytes=N-` and `If-Range: <validator>`:

| Response | Meaning | What happens |
|---|---|---|
| `206 Partial Content` | server resumes | append to the `.part` file |
| `200 OK` | file changed, or `Range` not supported | start from zero |
| `416 Range Not Satisfiable` | `.part` is already complete | rename to the final name |

**Whole crawl.** Progress is recorded in `<out>/.mydownloader-crawl.jsonl`: every discovered URL
and every finished one. Running the same crawl again skips finished URLs and fetches the rest,
including those that failed. The journal is deleted when a crawl finishes without errors. A
journal is only reused for the same start URL, depth and `--any-host` setting.

## Tests

```
cargo test
cargo clippy --all-targets --features gui
```

The integration tests start a small HTTP server written for the purpose (`tests/common/mod.rs`).
It supports `Range`, `If-Range` and `416`, keep-alive, and raw responses (chunked bodies, redirects,
broken headers), and can cut a connection in the middle of a body. The TLS tests generate a
self-signed certificate at run time.

## Layout

```
src/download.rs   streaming download with resume
src/crawler.rs    breadth-first, depth-limited crawler
src/extract.rs    link extraction from HTML and CSS
src/checksums.rs  SHA256SUMS lists: parsing, matching by name, loading
src/segmented.rs  parallel segments with per-segment resume
src/http.rs       one HTTP client type over two engines
src/native.rs     HTTP/1.1 client written from scratch (TCP, TLS, chunked, redirects, keep-alive)
src/polite.rs     retry policy, Retry-After, per-host pacing, speed limit
src/robots.rs     robots.txt parsing and cache
src/filters.rs    include/exclude patterns and size limit
src/journal.rs    crawl journal
src/manifest.rs   what was saved: SHA-256, validators, links; verify
src/rewrite.rs    links in saved pages and style sheets -> relative paths
src/events.rs     progress events (Reporter trait)
src/main.rs       command-line front end
gui/main.rs       egui desktop app
```

The engine only reports progress through the `Reporter` trait in `src/events.rs`; the command line
and the desktop app are thin front ends on top of it.

## Limitations

- Segmentation needs a server that answers `HEAD` or a one-byte ranged `GET` with `Accept-Ranges` or
  `Content-Range`, and a file of at least two segments; otherwise the file comes over one connection.
- The speed limit counts the bytes of the downloaded files; HTTP headers and `HEAD` or `robots.txt`
  requests are not counted.
- Links created by JavaScript are not seen (that would take a real browser).
- Files that differ only in unusual characters of their names are told apart by a tag, so their names
  are less readable; `/` and `/index.html` are one file.
- The `native` engine speaks HTTP/1.1 only; with a proxy configured it leaves everything to `reqwest`.
  A connection that fails because of the proxy is a network failure, so it does not fall back.

## License

Apache License 2.0, see [LICENSE](LICENSE).
