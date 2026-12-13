# IDM — Internet Download Manager

A fast download manager written in Rust. It has a small desktop window and a
command line.

It opens many connections to the server at the same time and fetches a
different part of the file on each one. This fills the network link better
than a single connection, so big files arrive faster.

## Speed features

- **Parallel connections.** Each file is cut into byte ranges. Every range has
  its own connection and its own file handle, so writes need no lock.
- **Small buffers, few system calls.** 64 KiB for each connection, so 16
  connections hold 1 MiB together, not 16 MiB.
- **Space reserved before download.** The file length is set at the start, so
  the disk does not fragment the file while it is written.
- **HTTP/2 and TLS with rustls.** No OpenSSL needed. `tcp_nodelay` is on, so
  small range requests leave at once.
- **Warm connection pool.** Range requests that must be retried reuse a
  connection where the server allows it.
- **Polite on busy servers.** A `429` or `503` answer is retried after the wait
  in its `Retry-After` header, with a small random delay per connection, so 16
  connections do not hit the server in one burst.
- **Smart defaults.** 4 connections per CPU core, at most 16. Parts smaller
  than 256 KiB are never created, because small parts are slower.
- **Two parts for each connection.** A fast connection takes a new part as soon
  as one is done, so one slow part does not hold up the end of the file.
- **Low memory.** The window uses the glow renderer only, so wgpu is not
  loaded at all. The runtime keeps at most 4 threads with 512 KiB stacks,
  and every connection has one 64 KiB buffer.
- **Release build settings.** Full link time optimisation, one codegen unit,
  no debug symbols.

## Get the source code

```sh
git clone https://github.com/gl1t4h/IDM.git
cd IDM
```

## Build from the source code

You need the Rust toolchain. If `cargo` is not installed yet, get it from
<https://rustup.rs> and open a new terminal.

On Windows you also need the C++ build tools. The rustup installer offers
them in the same setup. Select **Desktop development with C++**.

Go to the folder that holds `Cargo.toml`, then build:

```sh
cargo build --release
```

The first build takes about 10 minutes, because the window libraries are
built too. Later builds are much faster.

The program is now at:

- Windows: `target\release\idm.exe`
- Linux and macOS: `target/release/idm`

## Run the program

Run it from the folder that holds `Cargo.toml`.

Windows:

```sh
target\release\idm.exe
target\release\idm.exe https://example.com/big.iso
```

Linux and macOS:

```sh
./target/release/idm
./target/release/idm https://example.com/big.iso
```

The first command opens the window. The second starts a download in the
terminal. This README writes `idm` for the program you built.

To call it from any folder, copy it to a folder on your `PATH`, or build and
install it in one step:

```sh
cargo install --path .
```

For development use `cargo run --release` for the window and
`cargo run --release -- <URL>` for the terminal.

The window needs a desktop with OpenGL. That is normal on Windows, macOS and
most Linux desktops.

## The window

Run `idm` with no URL:

```sh
idm
```

A window opens. Then:

1. Paste the link into the **Link** box.
2. Click **Choose folder...** and pick where the file must go. The current
   folder is used if you do not pick one.
3. Click **Download**.

The window shows the file name, a progress bar, how much is done, the speed
and the time left. **Stop** ends the download and saves the progress.

The window always uses the default number of connections, the default retries
and can continue a stopped download. Use the command line when you need other
options.

## Command line

```sh
idm <URL> [<URL> ...] [options]
```

Simple download. The file name comes from the server, or from the URL:

```sh
idm https://example.com/big.iso
```

Choose the output file and 16 connections:

```sh
idm https://example.com/big.iso -o big.iso -c 16
```

Download several files into a folder:

```sh
idm https://example.com/a.zip https://example.com/b.zip -o downloads
```

Send a cookie or any other header. Repeat `-H` for more headers:

```sh
idm https://example.com/private.zip -H "Cookie: session=abc" -H "Referer: https://example.com"
```

### Options

| Option | Meaning |
| --- | --- |
| `-o, --output <PATH>` | Output file. With more than one URL it is the output folder. |
| `-c, --connections <N>` | Parallel connections for each file. Default: 4 × CPU cores, at most 16. |
| `-r, --retries <N>` | Retries for one connection before the download fails. Default: 8. |
| `--timeout <SECONDS>` | Time to wait for the server to answer. Default: 20. |
| `-H, --header <"NAME: VALUE">` | Add a request header. Can be given many times. |
| `--no-resume` | Ignore saved progress and start again. |
| `-q, --quiet` | No progress bar. |
| `-h, --help` | Show the help text. |
| `-V, --version` | Show the version. |

### Stop and continue

Press `Ctrl+C` to stop. Progress goes to a small side file next to the
download, for example `big.iso.idm.json`. Progress is saved every 2 seconds,
so a crash loses almost nothing.

Run the same command again to continue:

```sh
idm https://example.com/big.iso
```

IDM checks the URL, the file size and the `ETag` of the server. If the file on
the server changed, it starts again instead of mixing old and new data. The
side file is removed when the download is complete.

### Servers that cannot resume

Some servers do not support byte ranges. IDM then uses one plain connection
and shows the speed. A stopped download of this kind starts again from zero.

## What it does

1. Sends a one byte range request (`Range: bytes=0-0`). The answer gives the
   file size, the real file name and whether ranges work.
2. Splits the file into equal byte ranges, one per connection.
3. Each connection writes only its own range into the file, so the pieces
   arrive in parallel and no lock is shared.
4. A timer saves the byte count of every range to the `.idm.json` file.
5. When every range is complete, the state file is deleted.

## Limitations

- Only `http` and `https` URLs.
- No FTP, no BitTorrent and no video site support.
- Downloads run one URL after the other. Each URL uses all connections.
- The server may limit the number of connections. If downloads fail or get
  slower, lower `--connections`.
- The window downloads one file at a time.

## Project layout

```
IDM/
├── Cargo.toml
├── Cargo.lock
├── README.md
├── .gitignore
└── src/
    ├── main.rs      command line options and start up
    ├── gui.rs       the desktop window
    ├── download.rs  probe, range split, worker connections
    ├── progress.rs  progress for the terminal bar and the window
    ├── state.rs     saved progress for resume
    └── util.rs      file name and percent decoding helpers
```

`target/` and `*.idm.json` are in `.gitignore`.
