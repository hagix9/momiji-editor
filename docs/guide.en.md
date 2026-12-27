# Guide

[日本語](guide.md)

The shortcuts are the defaults. You can change them on the key screen in Settings.

## Opening it for the first time

Check the SHA-256 of the ZIP first. If it differs from the value on the release page, delete the file without opening it.

macOS (Terminal):

```bash
shasum -a 256 Momiji-Editor-0.1.0-macos-arm64.zip
```

Windows (PowerShell):

```powershell
Get-FileHash Momiji-Editor-0.1.0-windows-x86_64.zip
```

**macOS**: the first attempt shows a warning. Go to System Settings, Privacy & Security, scroll down, click "Open Anyway", then "Open".

**Windows**: when the blue SmartScreen window appears, choose "More info", then "Run anyway". A PC with Smart App Control turned on may refuse to start the program.

## Basic editing

| Action | macOS | Windows |
|---|---|---|
| New tab, open | ⌘N, ⌘O | Ctrl+N, Ctrl+O |
| Save, save as | ⌘S, ⇧⌘S | Ctrl+S, Ctrl+Shift+S |
| Save all | ⌥⌘S | Ctrl+Alt+S |
| Undo, redo | ⌘Z, ⇧⌘Z | Ctrl+Z, Ctrl+Y |
| Find | ⌘F | Ctrl+F |
| Search a folder (Grep) | ⇧⌘F | Ctrl+Shift+F |
| Go to line | ⌘G | Ctrl+G |
| Duplicate, delete lines | ⌘D, ⇧⌘K | Ctrl+D, Ctrl+Shift+K |
| Settings, help | ⌘,, F1 | Ctrl+,, F1 |

You can also drag files from Finder or Explorer into the window.

Right-click the text for a menu with cut, copy, paste, delete and more. A right click inside the selection, also a rectangular one, keeps it.

Change the text size from the View menu. On macOS you can also pinch on the trackpad, and on Windows you can turn the mouse wheel while holding Ctrl. Pinching on a Windows touchpad has not been verified.

## Rectangular selection and multiple cursors

| Action | macOS | Windows |
|---|---|---|
| Extend a rectangle | ⌥⇧⌘ and arrows | Alt+Shift and arrows |
| Add a cursor above or below | ⌥⌘↑, ⌥⌘↓ | Ctrl+Alt+↑, Ctrl+Alt+↓ |
| Add the next occurrence | ⌥⌘G | Ctrl+Alt+G |
| Select all occurrences | ⌃⌘G | Ctrl+Shift+L |

## Vi mode

Turn it on or off with "Toggle Vi Mode" in the menu. It covers common operations, not everything Vim can do.

## Markdown

⌘3 (Windows: Ctrl+Alt+3) opens the Markdown editing view and ⇧⌘V (Ctrl+Shift+V) switches the preview. There is also a split view. A preview can be exported to HTML and PDF.

## Outline

⌘2 (Ctrl+Alt+2) opens the outline view. ⌘Enter (Ctrl+Enter) adds an item on the same level and ⇧⌘Enter (Ctrl+Shift+Enter) adds one below it. Drag items to move them.

## Comparing files and folders

Two files are shown side by side; you can go from difference to difference and copy a change to the other side. A folder comparison lists files that exist on one side only or whose contents differ. Changes copied between files are written only when you save. Copying a whole file in a folder comparison writes at once.

## Encodings

The encoding is detected when a file is opened. A file that can be read in more than one encoding opens read-only, to prevent saving it wrongly (this is common with short files). Choose the encoding to edit it. A file with parts that cannot be read correctly is read-only too.

Files larger than 64 MiB open in a view for reading only.

## Saving and recovery

Unsaved edits are kept about every 30 seconds. After a crash, the next start offers them.

The notice shows the file name (or the first line of an untitled document), when the text was kept, and how it relates to the original file. When there are several candidates, choose one with "Previous" and "Next"; those of one document are listed from the newest.

- **Compare** shows the differences between the original file and the candidate on display. Both are read-only.
- **Restore** opens the candidate on display. The original file does not change until you save. Candidates of other documents stay. The other candidates of the same document leave the list: those proved to be contained in the restored text are deleted after you save, and the rest are offered again at the next start.
- **Discard…** asks first. "Discard" deletes the unsaved edits of that candidate for good; the original file is neither deleted nor changed. Esc, Enter and Space all keep the candidate.

If a notice says that autosave and recovery are off, stopped or protected read-only, nothing is kept. This happens, for example, when Momiji Editor is started twice. Save often.

When another program changes an open file, a notice appears. If you have unsaved edits, nothing is overwritten or reloaded without asking.

## AI features (optional)

They are off at first. To use them, you enter an OpenAI-compatible address and a model yourself. An AI that runs on your own computer works too.

- **You can check before sending.** The destination and the text are shown. Only the beginning of a long text appears, so use the buttons to show the full text and the instructions. No text is sent until you press "Approve & Send".
- Fetching the list of models and testing the connection contact the service without that screen. They do not send your document.
- **What happens after sending depends on the service.** Cancelling cannot take back data that has arrived or its cost. Read the service's terms before you send confidential text.
- **API keys** are stored in the macOS Keychain or the Windows Credential Manager, not in the settings file.
- You review an AI proposal as a comparison before applying it, and can undo it afterwards.

Nothing is sent to the developers of Momiji Editor.

## LAN sharing (optional)

Momiji Editors on the same network that enter the same four-character code share one text and one list of files. Receive a file by dragging it from the list or with "Save".

To use it safely:

- **Tell the code only to the people you want to share with.** Anyone who knows it can join and can change or erase the shared text.
- Use a code made with the "Auto" button. Avoid codes that are easy to guess, such as `1234`.
- Do not use it on networks you do not trust, such as Wi-Fi in shops and hotels.
- Turn sharing off when you have finished.
- Check who sent a file before you open it.

The traffic is encrypted, but some of the cryptographic libraries have had no formal third-party audit. It is not recommended for important secrets.

The shared text is not a tool for simultaneous editing. If two people type at once, one change can be lost.

On first use, macOS asks for "Local Network" access and Windows for firewall access. On Windows, allowing private networks only is recommended.

## Where settings and recovery data are kept

| | macOS | Windows |
|---|---|---|
| Settings | `~/.config/momiji-editor` | `%APPDATA%\Momiji Editor` |
| Recovery data, copies from before saving, last open documents | `~/.local/share/momiji-editor` | `%LOCALAPPDATA%\Momiji Editor\data` |
| API keys | Keychain | Credential Manager |

The recovery data folder holds the following, unencrypted:

- kept unsaved text
- **copies of files as they were before being overwritten** (up to 5 for each document, about 64 MiB in all)

A copy can remain even after you remove confidential text and save, or delete the original file. After working on confidential documents, or before giving the computer away, save what you need, quit Momiji Editor and delete this folder.

## Uninstalling

1. If you set up AI, delete the API key in Settings first. If you registered several services, select and delete them one by one.
2. Quit Momiji Editor and delete `Momiji Editor.app` or `momiji.exe`.
3. To remove the settings too, delete the two folders in the table above. **This also deletes kept unsaved text.**

## Going back to an older version

Make sure no recovery notice is showing, save every document and quit. Copy the recovery data folder to another place before you use the older version.
