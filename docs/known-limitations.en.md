# Known limitations (0.1.0)

[日本語](known-limitations.md)

## Untested environments

These have not been tested yet. That does not mean that they fail.

- Windows 11 Home, Windows 10, 200% scaling, several displays
- macOS versions other than 27 (not all have been checked)
- FAT and exFAT disks, OneDrive folders
- LAN sharing after waking from sleep or after a change of Wi-Fi or VPN
- LAN sharing with three or more real machines, between two Windows PCs, or for more than four hours

## Saving and recovery

- Files on a network (such as a NAS) are not supported. Copy them to an internal disk to edit them.
- On a disk where a safe save is not possible, saving may be refused. Save to another place.
- An interrupted save can leave a hidden file whose name starts with `.momiji-prev-` in the same folder. **It is the previous version: do not delete it until you know that the document is intact.**
- Untitled documents that begin with the same line can only be told apart by the time shown.
- A kept copy that cannot be proved safe to delete stays, so small records can build up in the recovery folder.
- If only the text of a kept copy is left and its details are lost, the recovery notice may not show it.

## Speed

- On Windows, starting or quitting has at times taken several seconds. The cause is not known.
- Drawing can lag in documents close to 64 MiB.

## LAN sharing

- Folders cannot be shared and an interrupted transfer cannot be resumed.
- One machine connects to at most seven others. Nothing counts the machines in the whole network.
- To stop others from guessing the code, sharing rests for 60 seconds after five encounters with a different code and stops after twenty in total. If many people on the same network use other codes, this can happen without any attack. Turn sharing on again when it does.
- A forced quit can leave a hidden file whose name starts with `.momiji-lan-` in the save folder or the temporary folder. You can delete it when it is not in use.

## Other

- Changing tabs with the mouse during Japanese conversion can treat the unfinished text in an unexpected way. Finish the conversion first.
- Changing the text size with a pinch on a Windows touchpad has not been verified. Use the View menu or Ctrl and the mouse wheel.
- On macOS the window can become a little taller each time you quit and open the program again.
- There is no automatic update.
