# MyDownloader

[![CI](https://github.com/lucadani7/MyDownloader/actions/workflows/ci.yml/badge.svg)](https://github.com/lucadani7/MyDownloader/actions/workflows/ci.yml)

**Download a file, or a whole web page with everything it links to, and never lose progress when
something goes wrong.**

## What is this?

Say a web page offers 200 PDFs, or a gallery of 500 pictures, or a few huge files. Saving them one by
one means 700 clicks, and if your connection drops at 90% of a 2 GB file, a browser usually makes you
start over.

MyDownloader does it for you. You paste the link, press **Start**, and it finds the files, saves them in
a folder you choose and shows the progress. If the connection drops, the laptop goes to sleep or you
close the window, press **Start** again and it continues **from where it stopped**, not from zero.

It comes as a desktop app (windows and buttons, no terminal needed) and as a command-line program for
people who like scripts. Both do the same thing.

## What can it do?

- **Download a page and what it links to.** You choose how far to follow links: only this page,
  one step further, two steps, and so on (*Depth*).
- **Pick up where it left off.** After an interruption it asks the server for the missing part only.
  If the file changed on the server in the meantime, it starts that file again instead of gluing two
  versions together.
- **Several downloads at once**, and big files split into parts fetched in parallel, with a
  progress bar for each file.
- **Retry on its own** when a server is busy or a connection hiccups, waiting a little longer each time.
- **Be polite to websites.** It respects the site's `robots.txt` (the notes a site leaves for robots), can
  pause between requests and can limit its speed, so it does not hammer small servers.
- **Choose what to get.** Only certain kinds of files, skip some addresses, ignore files above a size.
- **A queue.** Add several links and let it do them one after another; it tells you when it is done.
- **Check that nothing is damaged.** It records a fingerprint (SHA-256) of every file, can compare it
  with a list published by the site, and can re-check your folder later.
- **Keep a copy up to date.** On the next run it downloads only what changed, and it can fix the links
  in saved pages so the copy opens without internet.

## Get started

1. Download the version for your system from the
   [Releases page](https://github.com/lucadani7/MyDownloader/releases) (see [Install](#install)
   for the first-start message that macOS and Windows show).
2. Open **MyDownloader**, paste a link into **URL**, and choose the folder in **Save to**.
3. Press **Start / Resume**. To stop, press **Pause**; to continue later, press **Start / Resume** again.

![The MyDownloader window](docs/screenshot.png)

## What it does not do

It does not run the JavaScript of a page, so links that only appear after a script runs are not seen.
It does not sign in to websites, and it does not download streaming video. It also leaves alone what a
site's `robots.txt` asks robots not to touch (you can switch that off, but only do it for sites you own).

## Install

Each [release](https://github.com/lucadani7/MyDownloader/releases) has, for Linux (x86_64),
macOS (Apple Silicon and Intel) and Windows (x86_64), an archive with the command-line program
`mydownloader` and the desktop app `mydownloader-gui`, plus `SHA256SUMS` to check the downloads.

- **macOS app:** `MyDownloader-<version>-macos-<arch>.app.zip` holds `MyDownloader.app`. It is not
  signed with an Apple Developer ID, so the first time macOS says it cannot be opened: go to
  *System Settings > Privacy & Security* and press **Open Anyway** (or run
  `xattr -dr com.apple.quarantine MyDownloader.app`).
- **Windows:** unzip and run `mydownloader-gui.exe`. SmartScreen may warn about an unknown publisher:
  *More info > Run anyway*.
- **Linux:** the desktop app needs the GTK 3 libraries (`libgtk-3-0`). The archive also has a
  `.desktop` file and an icon for your application menu; the command-line program needs nothing extra.
- **Rust users:** `cargo install mydownloader` installs the command-line program, and
  `cargo install mydownloader --features gui` adds the desktop app.
- **Homebrew (macOS and Linux):**
  ```
  brew tap lucadani7/mydownloader
  brew install mydownloader                # command-line program
  brew install --cask mydownloader-gui     # desktop app, macOS only
  ```
  The app from the cask is the same unsigned one described above, so the first start needs
  **Open Anyway** too. The formula was tested on macOS; the cask has not been tried yet (it installs
  the same `.app.zip` as the download above).
- **Scoop (Windows):** `scoop bucket add mydownloader https://github.com/lucadani7/scoop-mydownloader`
  and then `scoop install mydownloader`. Not tested on Windows by the maintainer yet; if it does not
  work, use the `.zip` above and please open an issue.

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
(`page.html?id=2` becomes `page-1a2b3c4d.html`), so different queries do not overwrite each other. 
Names stay as close to the URL as a file system allows: `%20` becomes a space (`Raport final.pdf`),
and letters of any language are kept (`țară.txt`). Only what cannot be in a file name is replaced with
`_`: `/ \ : * ? " < > |` and control characters. Names Windows reserves (`CON`, `NUL`, `COM1`...) get a
`_` in front, trailing dots and spaces are removed, and a name over 200 bytes is shortened and tagged.
If two different URLs would still end up with the same file name (`/a%3Ab.txt` and `/a_b.txt`, or
`Report.pdf` and `report.pdf`, which are one file on a Mac or on Windows), the first keeps the plain
name, the other gets a short tag from its URL (`a_b-1f2e3d4c.txt`), and a note says so. `/` and
`/index.html` are the same file and are downloaded once. With `--rewrite-links` the links to such
files are written percent-encoded (`Raport%20final.pdf`), so a browser finds them.

*Upgrading:* before the names were made readable, `Raport%20final.pdf` was saved as `Raport_20final.pdf`. A
download made that way is fetched again under the new name by the next run (the old file stays on disk).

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

**Queue.** Under **Queue**, **Add URL above** puts the URL in a list; **Run queue** crawls the
waiting URLs one after another with the current settings (use ↑ ↓ ✕ to reorder or remove).
A crawl that fails is marked ✘ and the queue goes on; **Pause** stops the queue, and **Run queue**
continues where it stopped. The waiting URLs are remembered between launches. When a crawl or the
whole queue ends, the app shows a desktop notification (if the system has a notification service;
otherwise nothing happens). **Open folder** shows the save folder in the file manager.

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
  depends on. It speaks through `http://` proxies (below). No HTTP/2, no compression.

```
mydownloader --engine native https://example.com/file.bin
```

If a server answers in a way the native client rejects (a header line over 16 KiB, a chunk size
written oddly, a TLS failure), the request is repeated with `reqwest`, that site is served by
`reqwest` from then on, and the user sees a note (`note: ...` on the command line, `Note: ...` in the
GUI log). Network failures and timeouts do not trigger this.

**Proxies.** Both engines read `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY` (also in lowercase) and
`NO_PROXY` (`*`, `example.com`, `.example.com`, an address, or a network like `10.0.0.0/8`). The native
client implements the protocol side itself: an `https://` URL asks the proxy for a tunnel with
`CONNECT host:port`, and the TLS handshake then happens through it, with the real server, so the
certificate is still checked; an `http://` URL is sent to the proxy as a request that names the whole
URL (`GET http://host/path`). `http://user:password@proxy:3128` adds `Proxy-Authorization: Basic`. A
proxy of a kind it cannot use (`socks5://`, `https://`) is left to `reqwest` for every request, with a
note at the start.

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
src/native.rs     HTTP/1.1 client written from scratch (TCP, TLS, chunked, redirects, keep-alive, proxies)
src/proxy.rs      proxy settings from the environment, NO_PROXY matching
src/polite.rs     retry policy, Retry-After, per-host pacing, speed limit
src/robots.rs     robots.txt parsing and cache
src/filters.rs    include/exclude patterns and size limit
src/journal.rs    crawl journal
src/manifest.rs   what was saved: SHA-256, validators, links; verify
src/rewrite.rs    links in saved pages and style sheets -> relative paths
src/events.rs     progress events (Reporter trait)
src/main.rs       command-line front end
gui/main.rs       egui desktop app
gui/queue.rs      the crawl queue (no UI, unit-tested)
```

The engine only reports progress through the `Reporter` trait in `src/events.rs`; the command line
and the desktop app are thin front ends on top of it.

## Limitations

- Segmentation needs a server that answers `HEAD` or a one-byte ranged `GET` with `Accept-Ranges` or
  `Content-Range`, and a file of at least two segments; otherwise the file comes over one connection.
- The speed limit counts the bytes of the downloaded files; HTTP headers and `HEAD` or `robots.txt`
  requests are not counted.
- Links created by JavaScript are not seen (that would take a real browser).
- Files whose names would clash (only in a character a file system refuses, or only in letter case)
  are told apart by a tag, so those names are less readable; `/` and `/index.html` are one file.
- The `native` engine speaks HTTP/1.1 only, and only `http://` proxies; SOCKS and `https://` proxies
  are left to `reqwest`. A connection that fails because of the proxy is a network failure, so it does
  not fall back.

## License

Apache License 2.0, see [LICENSE](LICENSE).

## Releasing

1. Set `version` in `Cargo.toml`, commit it together with `Cargo.lock`, and push.
2. `git tag v0.1.0 && git push origin v0.1.0` (the tag must match the version). The
   [release workflow](.github/workflows/release.yml) builds the four targets, writes `SHA256SUMS`
   and publishes the release.
3. `cargo publish` puts the crate on crates.io (the first time: `cargo login` with a token from crates.io).
4. Optional: copy `mydownloader.rb` to `Formula/` and `mydownloader-gui.rb` to `Casks/` of a
   `homebrew-mydownloader` repository (then `brew install lucadani7/mydownloader/mydownloader`), and
   `mydownloader.json` to the `bucket/` folder of a Scoop bucket repository.

The files in `assets/icons/` come from the icon drawn in `gui/icon.rs`; `packaging/make_icons.py`
regenerates them if the drawing changes. The app bundle for macOS is not notarized, because that needs a paid
Apple Developer account; Homebrew casks that fail the Gatekeeper check are no longer accepted in the
main `homebrew/cask` repository, which is why the cask is meant for your own tap.
