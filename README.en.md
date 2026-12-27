# Momiji Editor

[日本語](README.md)

A cute, light and capable text editor for Japanese and other text, and for code. It works the same way on macOS and Windows. It is a native application written in Rust and uses no web browser components.

![Markdown split view](docs/images/markdown-split-en.jpg)

## Features

- **Text editing**: tabs, undo and redo, find and replace, moving, duplicating and joining lines, shortcuts you can change
- **Rectangular selection and multiple cursors**
- **Vi mode**, off until you turn it on
- **Markdown**: edit, split view, preview, export to HTML and PDF
- **Outline**: write long texts while rearranging the headings
- **Compare** two files or folders and copy changes from one side to the other
- **Grep** through a folder
- **Encodings**: UTF-8, UTF-16, Shift_JIS (CP932), EUC-JP and others; LF, CRLF and CR line ends
- **Saving and recovery**: unsaved edits are kept at intervals; after a crash you can compare and restore them
- **AI (optional)**: summaries, translation, proofreading and more. **Everything else works without it**
- **LAN sharing (optional)**: pass text and files between Momiji Editors on the same trusted network

AI and LAN sharing do not communicate until you turn them on.

![Editing code in the dark theme](docs/images/code-dark-ja.jpg)

## Supported systems

| | Build | Tested on |
|---|---|---|
| macOS | Apple silicon (arm64) | Two Apple silicon Macs (one runs macOS 27.2) |
| Windows | 64-bit (x86_64) | Windows 11 Pro, one machine |

There is no build for Intel Macs. Other system versions and Windows 11 Home have not been tested. See the [known limitations](docs/known-limitations.en.md).

## Download and start

Download the ZIP from the release page and unpack it. There is no installer.

- **macOS**: move `Momiji Editor.app` to Applications and open it.
- **Windows**: put `momiji.exe` in any folder and open it. Administrator rights are not needed.

This version is neither notarized by Apple nor signed for Windows, so the system shows a warning the first time. Before you open it, check that the SHA-256 of the ZIP matches the value on the release page. The [guide](docs/guide.en.md#opening-it-for-the-first-time) has the steps.

## Documents

- [Guide](docs/guide.en.md)
- [Known limitations](docs/known-limitations.en.md)
- [Building from source](docs/build.md)
- [Changes](CHANGELOG.md)
- [Reporting problems and contributing](CONTRIBUTING.md)
- [Reporting security problems](SECURITY.md)

## Licence

[Apache License 2.0](LICENSE). The licences of the libraries are in `THIRD-PARTY-LICENSES.txt` in each download.
