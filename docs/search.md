# Search syntax

Type in the search box (Ctrl+F). The panel below it picks the scope (this folder, subfolders or the
whole computer) and the filters. Press Alt+Down to enter the panel. This folder is filtered fuzzily, so `rprt` finds
`report`. Subfolders and the whole computer list the names that contain the words as typed; names
that only have their letters in order wait under "Similar results" until it is opened, and show right
away when nothing matches as typed. Start with `'` (`'report`) for exact matches only. Filters can
also be typed and combined:

| Filter | Example | Meaning |
| --- | --- | --- |
| `type:` | `type:image;video`, `type:folder` | Kind of file: folder, document, image, audio, video, archive, code, app |
| `ext:` or `*.` | `ext:pdf;docx`, `*.png` | File extension |
| `size:` | `size:>10mb`, `size:1mb..10mb`, `size:large` | File size (`empty`, `tiny`, `small`, `medium`, `large`, `huge`, `gigantic` as in Everything) |
| `dm:` | `dm:today`, `dm:7d`, `dm:2026-11`, `dm:>2026-01-01` | Date modified: a keyword, the last N hours/days/weeks, or a date range |
| `file:` / `folder:` | `folder: photos` | Only files or only folders |
| `folder\name` | `docs\report` | Name inside a folder whose name matches `docs` |
| `content:` | `content:"due date"` | Text inside files, including PDF and Office documents (this folder and subfolders) |

Use the switches in the search box to toggle **Regex** (Alt+R), **Match case** (Alt+C)
and **Whole word** (Alt+W) in all three scopes. When space is tight, click the scope arrow
to reach the switches. The arrow also lets you change scope without clearing your query.
Turn on any combination to match file and folder names without fuzzy results. For example,
**Regex** with **Match case** finds `Report12.pdf` with `^Report\d+\.pdf$` and skips `report12.pdf`.
**Whole word** matches `cat` in `cat.txt` but skips `cats.txt` and `my_cat.txt`.
Named filters such as `ext:pdf` still apply. These switches leave file content searches unchanged.

With filters but no name (`ext:pdf dm:7d`), results are listed newest first. Date keywords also work
in the interface language (今天, 本周, 本週…). On the whole computer, what you open often ranks higher;
turn it off or clear it in Settings › Search.
