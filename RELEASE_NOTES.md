# Ferail 0.8.8 - Disk Usage file actions

## Changes in 0.8.8

- **Right-click the largest-files list in Disk Usage.** Each file in the
  list beside the treemap has the same menu as a tile of the map: Open,
  Open in New Tab, Reveal, Get Info, Copy, Copy Path and Move to Trash. A
  right-click on a selected file acts on the whole selection, and a
  double-click opens the file.
- **Show in Enclosing Folder.** A new item in both Disk Usage menus opens
  the folder that holds the file in a new tab, with the file selected.
- **Smoother drawing on AROS.** Ferail draws at the display's refresh rate
  instead of about 30 frames a second, and only when something changed.

## Before updating

- The new Disk Usage menu was checked on macOS only.
- The Windows installer and portable build are unsigned. The macOS disk
  image uses Developer ID signing and Apple notarization.
