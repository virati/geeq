# geeq

A minimal, fast, geeqie-style image viewer written in Rust with [egui](https://github.com/emilk/egui)/[eframe](https://github.com/emilk/egui).

![geeq screenshot](docs/screenshot.png)

## Commands

Install, then add `cgeeq` and `pgeeq` as links to the same binary (once;
they keep working across reinstalls):

```sh
cargo install --path .
ln -sf geeq ~/.cargo/bin/cgeeq
ln -sf geeq ~/.cargo/bin/pgeeq
```

Run:

```sh
geeq [file-or-folder]    # compact UI with the Files panel open
cgeeq [file-or-folder]   # compact UI, just the picture
pgeeq [file-or-folder]   # photography: full UI with EXIF/histogram and folder plots
```

The compact UI is a full-window picture with everything else in the
right-click radial menu. Press and hold the right button, move toward an
item, and let go to pick it; a quick right-click leaves the menu open for
clicking. `C`, Options or Full in the radial menu switches to the full UI
(folder list, EXIF/histogram panel, rotate bar) and back.

Video mode: add `--video` (or `-V`) to either command.

The Files panel header has a single **Types** dropdown matrix next to the file count (rows: Images, 📷 Raw, 📄 PDF, 🎬 Video; columns: Hide, List [videos without previews], Show, Only, plus Show all), `⇅` sort (cycles name A→Z → time newest first → size largest first), and `⊞ Group` (cycles off → Year → Month by modified date, with collapsible headers). Folders always list by name, and Options has separate toggles for **Show hidden folders** and **Show hidden files**. Settings are saved in `~/.config/geeq/sort.txt`, `group_by.txt`, `show_hidden_folders.txt`, `show_images.txt`, `show_raws.txt`, `show_pdfs.txt`, and `videos.txt`.

kgallery: press `K` (or pick KGal in the radial menu, or start with `--kgallery`) to play the videos of the folder together in a looping NxN grid (needs libmpv). The videos are picked at random from the whole folder: the order is shuffled each time kgallery opens, and paging through the grid shows every video once. `Left`/`Right` change page (the next and previous pages are preloaded), `+`/`-` change the grid size (columns x rows, up to 8x6, not always square), `Space` pauses, `F11` is fullscreen, `Esc`/`Q` returns. `GEEQ_HWDEC` overrides mpv's hardware decoding (default `auto-safe`).

kgallery grid: `--nn 5` (or `--nn=5`) makes it a square 5x5 grid (1 to 6). Without it the grid is picked from the number of videos.

kgallery shuffle: `geeq --kgallery --shuffle` starts every video at a random spot (0 to 90 percent of its length). Paging back to a page, and the slideshow replay, pick new random spots. After the first pass each clip loops from its start.

kgallery sound output: always the HDMI out (`pulse/alsa_output.pci-0000_01_00.1.hdmi-stereo`); `GEEQ_AUDIO_DEVICE` overrides it.

kgallery sound: one tile has the sound, framed in yellow. By default it is the tile under the mouse; `R` cycles through the tiles every 5 seconds, `F` goes back to the tile under the mouse (`A` toggles between the two). `M` mutes and unmutes (the title shows "muted").

kgallery slideshow: `S` toggles it. Each page plays every video N times (`[` / `]`, default 2), waits T seconds after the last play (`,` / `.`, default 2.0, steps of 0.5) and moves to the next page, wrapping at the end of the folder. In a grid, a clip that finished its plays holds its last frame until the longest clip on the page is done.

To play the shown video, pick Player in the radial menu or the 🎞 smplayer button above the frame sheet (needs `smplayer` on `PATH`).

To edit the selected picture in snaplite, pick 🎨 Snaplite in the radial menu (JPEG, PNG, WebP, GIF, BMP and AVIF; not raw files). It opens in Firefox. geeq looks for snaplite at `~/xcloud/projects/tools/snaplite/index.html`, then `~/mob/projects/tools/snaplite/index.html`; set `GEEQ_SNAPLITE` to its `index.html` to use another copy. The picture is handed over as a script in `$TMPDIR/geeq-snaplite/` (a `file://` page can't read local files directly); those files are cleared with the temp dir.

To send the selected file to another device via KDE Connect, pick 📱 Send in the radial menu (needs `kdeconnect-handler` on `PATH`).

## Features

- **Folder navigator + file list** on the left, open at start in `geeq` and `pgeeq`, toggled with Files in the radial menu (`.`/`..` entries, hidden-file toggle, recently-active directories weighted by usage)
- **Opens on the top photo**: launching geeq or entering a folder opens the folder's first image (or the file you passed on the command line)
- **Thumbnail grid**: `G` (or Options → Thumbnail grid) swaps the image view for a full-space grid of the whole folder (filenames hidden by default, toggleable via **Names** in the bottom bar; use the **Min size** slider at the bottom to set each photo's minimum size while automatically filling the available width/space, saved to `~/.config/geeq/grid_min_size.txt`). Arrow keys move between cells, `Enter` or a click opens the photo, `Ctrl+Click` / `Shift+Click` / the top-left corner check circle multi-select photos, and right-click opens the group/Move radial (quick right-click toggles group `0` / clipboard; never Delete). Turn on Options → *Start in thumbnail grid* to open geeq in the grid every time (saved to `~/.config/geeq/start_in_grid.txt`)
- **Fast keyboard browsing**: `↑`/`↓` or `[`/`]` step through images, with fast auto-repeat while held
- **Image view** that fits the available space, with GPU-cheap zoom (`Ctrl`+scroll wheel zooms into the spot under the mouse cursor; `+`/`-` zoom around the center; `0` resets) and drag-to-pan
- **Display-only rotation** via Rotate in the radial menu (90° counter-clockwise per pick), or the left/right/reset bar in the full UI (doesn't touch the file on disk)
- **EXIF**: key fields (date, ISO, shutter speed, f-stop, focal length) shown up front, everything else in a collapsible section
- **RGB histogram** and a small radial HUD overlay of the current shot's exposure settings
- **Directory-wide analytics**: a 3-axis exposure phase plot (f-stop / ISO / shutter speed) and a sharpness (Laplacian variance) histogram across every image in the folder, both scanned in the background
- **Multi-file selection**: select multiple files in either the file list or the thumbnail grid using `Ctrl+Click` (toggle), `Shift+Click` (contiguous range; `Ctrl+Shift+Click` adds a range), the hover corner check circle in the thumbnail grid, `Shift+Arrows` (range), `Ctrl+Arrows` + `Space` (non-contiguous keyboard selection), or `Ctrl+A` (select all); `Esc` clears. When files are selected, a compact selection strip appears in the bottom bar with one-click color-coded **`0`–`4`** label toggles, **Move…**, **All**, and **×**. Number keys (`0`–`4`, `\`), right-clicking any selected item (radial label/Move/Delete), dragging onto folders or out to other apps (Wayland `text/uri-list`), and KDE Connect **Send** all act on the entire selection at once, with single-step `Ctrl+Z` **Undo** for batch moves and trashes
- **Numbered label groups (`0`–`4`) & bottom bar**: five color-coded session groups (`0`–`4`). Group **`0`** is always loaded into the system clipboard (shell-quoted, space-separated paths for pasting into a terminal as arguments to `cp`/`mv`/etc.): quick right-click a file row or grid cell, or press `0` / `\`, to toggle the target file(s) in group `0`. Press `1`–`4` (or flick into the tight inner `0`–`4` ring of the file-list, grid, or main image radial) to toggle groups `0`–`4` without overwriting the clipboard on `1`–`4` (batch labeling completes partial selections first, then removes all on a second toggle). Tagged files show color-coded badges in the file list and thumbnail grid (and `[0,3]` in the caption). Whenever any group has files, the **bottom bar** shows group `0` (live clipboard) and one-click **Copy**, **Sel** (select that group's files in the current folder), **RAW** (Pull RAW), and **×** (clear) buttons for each active group. While filter mode (`F`) is on, `1`–`9` toggle looks instead. Groups live for the session only
- **Pull RAW**: for each photo in a group, finds the raw with the same name on the camera card and copies it next to the photo (`.ARW`, `.RW2`, `.CR2`, … any raw extension; existing files are never overwritten). The card is found by name, not by path, so it does not matter that the JPEGs were copied elsewhere first: the mounted drives under `/run/media/$USER` and `/media` that have a `DCIM` folder are searched, the card folder named like the photo's folder first (`139_PANA`), then every other folder on the card. To use a card mounted elsewhere, put its mount point (or its `DCIM` folder) in `~/.config/geeq/card_root.txt`
- **File list menu & main image radial**: right-clicking a file row opens a 3-zone radial menu:
  - **Quick right-click** (press & release without dragging) toggles the file in group **`0`** (always loaded into the clipboard).
  - **Center**: compact safe dead zone (holding still briefly and releasing leaves the menu open for clicking; dragging back to the center cancels).
  - **Inner ring**: five numbered groups **`0`–`4`** (also embedded inside the main image right-click radial, inside the `Files / Info / …` ring).
  - **Far outer ring** (file list only): split **🗑 Delete** (left) and **➜ Move** (right). Entering Move opens a folder column to its right (up: parent ⬆ & siblings; down: subfolders; middle: 📂 Choose folder…); sliding back left closes it. Delete lives only in the file list menu, never on the picture or the grid
- **Delete**: only the far-left 🗑 Delete arc of the file list menu, then a confirm: "Trash <file>? No / Yes" (No under the pointer, Yes off to the right; Enter is Yes, Esc is No). Only Yes trashes it. It moves the file to the freedesktop trash (the `trash` crate: the drive's `.Trash-$UID` or `.Trash/$UID`, else the home trash; never a plain delete). The notice at the bottom has **Undo**, and `Ctrl+Z` undoes the last delete or move. Undo refuses if a file now sits at the old path
- **Move**: the far-right ➜ Move arc of the file list menu, or the far ➜ Move… slot past the picture radial. Reach it and a column of folders opens: up from it, the folders a level up (the parent ⬆, then its other subfolders); down from it, the subfolders. Release on one to move the file there; release on 📂 Choose folder… / ➜ Move… itself to choose any folder. You can also drag a file (row, grid cell, or the picture when not zoomed in): while dragging, the folders a level up show along the top of the window (and the subfolders, when the folder panel is hidden), and the folder panel's `..` and subfolders take drops too. Dropping past the window edge still hands the file to other apps. Moves never overwrite: a name clash is refused and shown in the notice
- **Live filters**: load the looks exported from [snaplite](../snaplite) (Looks → Export looks → `snaplite-looks.json`) via Options → Live filters → Load looks. With filter mode on (`F`), toggle looks with the number keys `1`–`9` or the list; they stack in the order switched on and are applied on the fly to every image as you browse. Display-only, like rotation: files on disk are never touched. The pixel pipeline is a Rust port of snaplite's engine; geometry (crop/rotate) isn't part of a look.
- **Slideshow / screensaver**: `S` (or Options → Slideshow) goes fullscreen and cycles the folder every 3–30 s (default 7, optional shuffle) with the currently selected live filters applied. `Esc`, `S` or a click exits; arrow keys still step manually
- **Animated GIFs and WebPs** play in the viewer, showing the first frame while the rest decode (Pause in the radial menu, frame counter in the caption); live filters apply to every frame
- **Camera raw / DNG**: `.dng`, `.raw`, `.rw2`, `.cr2`/`.cr3`, `.nef`, `.arw`, `.raf`, `.orf`, `.pef` and more open like any other photo (via [rawler](https://crates.io/crates/rawler)). Uses the embedded full-size preview when the file has one, otherwise develops the raw data. Display only; the files are never touched
- **PDF preview**: `.pdf` files list like photos and open as pages 1 and 2 side by side (one page for a one-page PDF), rendered at screen size by poppler's `pdftoppm`, both pages at once. Grid thumbnails render at thumbnail size. Zooming in re-renders the pages sharp at the shown size once the zoom holds still. The Info panel shows the document info (title, pages, author, page size, dates) and the caption the page count. Reader (radial menu, or the full UI header) opens the PDF in your default PDF app
- JPEG decoding via libjpeg-turbo (`turbojpeg`); everything else via the `image` crate

## Running

```sh
cargo run --release
```

## Building

Requires a system install of `libjpeg-turbo` (for the `turbojpeg` crate). PDF preview needs poppler's `pdftoppm` on `PATH`.
