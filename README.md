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
extracted from `a`, `area`, `link`, `img`, `script`, `source`, `video`, `audio`, `iframe` and
`embed` elements. By default pages are only *expanded* (searched for further links) on the
start host; files they link to are downloaded wherever they live. `--any-host` lifts that limit.

### Where files go

Files are saved as `<out>/<host>/<path of the URL>`. A URL ending in `/` is saved as
`index.html`. When a URL has a query string, a short hash of it is added to the file name
(`page.html?id=2` becomes `page-1a2b3c4d.html`), so different queries do not overwrite each other.

## Desktop app

```
cargo run --release --features gui --bin mydownloader-gui
```

Enter a URL, pick the folder with **Browse**, choose depth and parallelism, then press
**Start / Resume**. **Pause** stops the crawl; **Start / Resume** on the same URL and folder
continues it. The app remembers its settings between launches (in the system config folder,
as `MyDownloader/settings.json`).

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
It supports `Range`, `If-Range` and `416`, and can cut a connection in the middle of a body.

## Layout

```
src/download.rs   streaming download with resume
src/crawler.rs    breadth-first, depth-limited crawler
src/extract.rs    link extraction from HTML
src/journal.rs    crawl journal
src/events.rs     progress events (Reporter trait)
src/main.rs       command-line front end
gui/main.rs       egui desktop app
```

The engine only reports progress through the `Reporter` trait in `src/events.rs`; the command line
and the desktop app are thin front ends on top of it.

## Limitations

- `robots.txt` is not read and requests are not rate-limited: be considerate with sites that are not yours.
- Links created by JavaScript are not seen, and links inside the downloaded pages are not rewritten for offline browsing.
- Two URLs that map to the same local file are downloaded once.

## License

Apache License 2.0, see [LICENSE](LICENSE).
