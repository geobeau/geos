# GeOS Kindle Reader — UI & Rendering Specification

Reconstructed from the ARMv7 `kindle-reader` binary and verified against real touch-event logs on the Kindle Paperwhite 4 display (`1072 × 1448`, 300 DPI, 8-bit grayscale framebuffer, stride `1088`).

---

## 1. Display, Color Polarity & Typography

| Property | Value | Notes |
| --- | --- | --- |
| Resolution | `1072 × 1448` px | Framebuffer stride `1088` bytes/row |
| Physical DPI | `300.0` DPI | `PX_PER_PT = 300.0 / 72.0 = 4.1666665` |
| Pixel Format | 8-bit grayscale | `0x00` = black, `0xFF` = white |
| Shell Theme (Library / Menu / Keyboard / Anki) | Dark-mode TUI | `0x00` background, `0xFF` borders/text; selected row inverted (`0xFF` bg, `0x00` text) |
| Reader Day Mode (`night = false`) | Light paper | `0xFF` background, `0x00` text/borders |
| Reader Night Mode (`night = true`) | Inverted dark | `0x00` background, `0xFF` text/borders |
| Embedded Font | `Droid Sans Mono` (`assets/DroidSansMono.ttf`, 108,128 B) | Loaded via `fontdue 0.9.5`; curly quotes normalized (`‘’` -> `'`, `“”` -> `"`); combining marks `U+0300..=U+036F` overlaid on previous cell |

### Font Metrics (`Droid Sans Mono`, `units_per_em = 2048`, `adv_M = 1229`, `ascent = 1900`, `descent = -500`)

| Role | Size (`px`) | `char_w` | `ascent` | `line_h` | Used In |
| --- | --- | --- | --- | --- | --- |
| `font_small` | `24.0` | `15` | `22` | `29` | Battery digits, list authors, slider min/max labels |
| `font` (body) | `34.0` | `21` | `32` | `40` | All titles, buttons, status bars, dialogs, list rows |
| `font_big` | `48.0` | `29` | `45` | `57` | Anki flashcard prompt (front side) |

### Core Drawing Primitives
- **Box border (`draw_rect`)**: `2` px solid outline.
- **Titled box (`draw_box`)**: `2` px white outline with title overlaid on the top border at `x = r.x + char_w`, `y = r.y - line_h / 2 + 1` (top border cleared behind text).
- **Double horizontal rule**: Two `2` px bars separated by a `2` px gap (`cy - 3..cy - 1` and `cy + 1..cy + 3`).
- **TUI Progress Bar (`draw_progress_bar`)**: `[` + `100` px bar (20 segments of `5` px; solid filled for progress, dotted checkerboard for remaining) + `] {:>3}%`.
- **Battery Icon (`draw_battery`)**: Body `w = 7 * char_w / 2 = 73` px, `h = 8 * line_h / 10 = 32` px, `2×2` corner cutouts, `5` px positive nub on right, centered percentage digits in `font_small` (solid inverted warning fill when `< 15%`).

---

## 2. Screen 1 — Library View (`Ui::draw_library`)

Layout formulas (`W = 1072`, `H = 1448`, `char_w = 21`, `line_h = 40`):
- `top_h = line_h + 16 = 56`
- `box_top = top_h + line_h / 2 + 6 = 82`
- `list_inner_top = box_top + line_h / 2 + 6 = 108`
- `list_bottom = H - 8 = 1440`
- `right_w = (W * 46) / 100 = 493`
- `left_w = W - right_w = 579`
- `list_w = (W * 48) / 100 = 514`
- `max_chars = (list_w - 48) / char_w - 3 = 19`

### Top Status Bar (`y = 0..56`)
Double horizontal rule at `y = 25..27` and `y = 29..31` with evenly spaced pills (8 px black padding around each pill):
1. `"GeOS v<version>"` (left margin `x = 24`)
2. Local time `HH:MM`
3. `"[WiFi]"` or `"[No WiFi]"`
4. Optional sync status message (when active)
5. Battery icon (`73 × 32` + `5` px nub)
6. `"[X]"` right-aligned inside `quit_btn`

### Panels & Hitboxes (`1072 × 1448`)

| Element | Rect `(x, y, w, h)` | Bounds `(x0..x1, y0..y1)` | Action / Notes |
| --- | --- | --- | --- |
| Quit (`[X]`) | `(977, 0, 95, 56)` | `x: 977..1072, y: 0..56` | `LibraryAction::Quit` — verified against log tap `(1015, 50)` |
| Left Library Box | `(8, 82, 514, 1358)` | `x: 8..522, y: 82..1440` | Title `" Library (N Books) "` or `" Library (N/M Books) "` |
| Book Rows | `x = 16, w = 498` | Dynamic `y` starting at `108` | `LibraryAction::Select(i)`; up to 2-line title + author + progress/size; `row_gap = 4` |
| Search Clear Bar | `(16, 1390, 498, 46)` | Bottom of left box (when active) | `LibraryAction::ClearSearch` — `" Search: <query> [X]"` |
| Scroll Up | `(522, 82, 33, 72)` | `x: 522..555, y: 82..154` | `LibraryAction::ScrollUp` (triangle arrow + scrollbar track) |
| Scroll Down | `(522, 1368, 33, 72)` | `x: 522..555, y: 1368..1440` | `LibraryAction::ScrollDown` |
| Book Preview Box | `(571, 82, 493, 1198)` | `x: 571..1064, y: 82..1280` | Title `" Book Preview "` |
| Cover Frame | `(583, 114, 469, 479)` | `x: 583..1052, y: 114..593` | `LibraryAction::Open` on tap; inner cover thumbnail `449 × 459` at `(593, 124)` (`10` px inset); `"no cover"` fallback |
| Metadata Block | `x = 587, y = 609..1164` | Below cover frame | `Title:`, `Author:`, `Format:`, `Size:` (remote), `Progress:` |
| Open / Download | `(587, 1176, 461, 92)` | `x: 587..1048, y: 1176..1268` | `LibraryAction::Open` — verified against log tap `(859, 1235)`; shows progress bar during download |
| Actions Box | `(571, 1308, 493, 132)` | `x: 571..1064, y: 1308..1440` | Title `" Actions "` |
| Sync | `(587, 1336, 145, 92)` | `x: 587..732, y: 1336..1428` | `LibraryAction::Sync` |
| Search | `(744, 1336, 145, 92)` | `x: 744..889, y: 1336..1428` | `LibraryAction::Search` |
| Menu | `(901, 1336, 145, 92)` | `x: 901..1046, y: 1336..1428` | `LibraryAction::Menu` |

---

## 3. Screen 2 — Settings / Menu View (`Ui::draw_menu`)

Dark-mode TUI with double-ruled `" Menu "` header bar (`y = 0..56`), battery + `"[X]"` quit button, three bordered sections, and bottom `"Back"` button:

| Element | Rect `(x, y, w, h)` | Action / Notes |
| --- | --- | --- |
| Quit (`[X]`) | `(977, 0, 95, 56)` | `MenuAction::Quit` |
| `" BookOrbit "` Section Box | `(24, 92, 1024, 164)` | Container for sync auto-download toggle |
| Auto-Download Toggle Row | `(40, 134, 992, 92)` | `MenuAction::ToggleAutoDownload` — `"Automatically download newly added books"` + `[ON]`/`[OFF]` |
| `" System "` Section Box | `(24, 288, 1024, 164)` | Container for OTA firmware/app update |
| **Update GeOS Button** | `(40, 330, 992, 92)` | `MenuAction::CheckUpdate` — `"Update GeOS"` + `"v<version> >"` (triggers GitHub Releases OTA) |
| `" Beta "` Section Box | `(24, 484, 1024, 164)` | Container for flashcard module |
| Open Surprise Button | `(40, 526, 992, 92)` | `MenuAction::OpenSurprise` — `"Open surprise"` + `">"` (launches Anki deck) |
| Back Button | `(24, 1332, 1024, 92)` | `MenuAction::Back` |

---

## 4. Screen 3 — Search Keyboard Overlay (`Ui::draw_keyboard`)

Centered double-bordered modal `(8, 404, 1056, 640)`:
- Header `"Search"` + bordered input box with `_` cursor.
- Four QWERTY rows (`94 × 90` px keys, `100` px horizontal stride, `98` px vertical stride):
  - Row 0: `1 2 3 4 5 6 7 8 9 0`
  - Row 1: `q w e r t y u i o p`
  - Row 2: `a s d f g h j k l`
  - Row 3: `z x c v b n m`
- Bottom control row (`h = 90`, `10` px gap, spanning `x = 36..1036`):
  - `Del` (`w = 150`), `Space` (`w = 270`), `Clear` (`w = 180`), `Cancel` (`w = 200`), `OK` (`w = 160`).

---

## 5. Screen 4 — Reader View & Overlays (`ReaderUi`)

### Page Area & Top Status Bar
- **Top Status Bar**: `(0, 0, 1072, 56)` (`bar_h = 56`), double horizontal rule, `[HH:MM]` at `x = 24`, `[p. X/Y · N%]` (or `[p. ?/? · N%]` while counting) centered, battery icon at `x = 970`.
- **Rendered Book Page**: `(0, 56, 1072, 1392)` (`1072 × 1392`), reflowable EPUBs laid out via MuPDF at `300 DPI` (`w_pt = 257.28`, `h_pt = 334.08`, default `9.0 pt`, user CSS `@page { margin: 6mm 5mm 6mm 5mm !important; } body { margin: 0 !important; }`). Fixed-layout PDFs scale-to-fit centered.

### Page Tap Zones (`ReaderUi::hit_reader`)

| Zone | Condition (`1072 × 1448`) | Action | Log Verification |
| --- | --- | --- | --- |
| Top 12% Strip | `y < 173` (`(H * 12) / 100`) | `ReaderAction::Menu` | — |
| Left Third | `y >= 173 && x < 357` (`W / 3`) | `ReaderAction::Prev` | — |
| Middle Third | `y >= 173 && 357 <= x < 714` | `ReaderAction::Menu` | Verified `(685, 595)` and `(627, 527)` |
| Right Third | `y >= 173 && x >= 714` (`2W / 3`) | `ReaderAction::Next` | Verified `(962..994, 579..667)` |

### Reader Menu Overlay (`y = 56..256`, `2` px bottom rule at `y = 252`)

| Row | Button | Label | Rect `(x, y, w, h)` | Action | Log Verification |
| --- | --- | --- | --- | --- | --- |
| Row 1 (4 cols, `w = 251`, gap `12`) | 0 | `Close book` | `(16, 56, 251, 92)` | `ReaderMenuAction::Library` | Verified `(187, 121)` |
| Row 1 | 1 | `Night` / `Light` | `(279, 56, 251, 92)` | `ReaderMenuAction::ToggleNight` | Verified `(433, 112)` |
| Row 1 | 2 | `A-` | `(542, 56, 251, 92)` | `ReaderMenuAction::FontDec` | — |
| Row 1 | 3 | `A+` | `(805, 56, 251, 92)` | `ReaderMenuAction::FontInc` | — |
| Row 2 (3 cols, `w = 338`, gap `12`) | 4 | `Lum-` | `(16, 156, 338, 92)` | `ReaderMenuAction::LumDec` | — |
| Row 2 | 5 | `Lum+` | `(366, 156, 338, 92)` | `ReaderMenuAction::LumInc` | — |
| Row 2 | 6 | `Jump to` | `(716, 156, 338, 92)` | `ReaderMenuAction::JumpTo` | — |
| Outside | — | — | Any tap outside buttons | `ReaderMenuAction::Dismiss` | — |

### Reader Sub-Dialogs
1. **Text Size Dialog (`draw_text_size_dialog`)**: Centered double-bordered box `(80, 550, 912, 347)`. Title `"Text size"` (or `"Applying N pt"`), slider track `x = 132..940` (`w = 808`) with 11 ticks (`6..=16` pt), `8 × 48` knob, min/max labels `"6"` / `"16"`, and 3 buttons (`h = 92`, `w = 274`): `A-` (`x = 108`), `A+` (`x = 398`), `OK` (`x = 688`).
2. **BookOrbit Sync Dialog (`draw_sync_dialog`)**: Centered double-bordered box (`h = 260`), header `"BookOrbit has a newer position"`, 2 info lines (remote page/percentage + device/age), and 2 buttons (`h = 64`): `Jump` (left) and `Stay` (right).
3. **Jump-to-Page Bar (`draw_jump_bar`)**: Bottom overlay `(0, 1264, 1072, 184)` with double top rule, scrubber track `(64, 1328, 944, 24)`, `"prev p. X"` marker below track, and `"new p. Y"` marker above track.

---

## 6. Screen 5 — Anki Flashcard View (`src/anki.rs` using `Ui` primitives)

- **Top Status Bar**: Standard `Ui::draw_status_bar` (`y = 0..56`, includes `quit_btn`).
- **Deck Box**: `(8, 82, 1056, 76)`, titled `" Deck: <name> (done/total) "`, progress bar at `(24, 108)` and `"{left} left"` at `(313, 108)`.
- **Card Box**: `(8, 190, 1056, 1026)`, titled `" Card "`:
  - Top 45%: wrapped prompt in `font_big` (`48 px`, max 5 lines).
  - Horizontal `2` px dashed divider (`14` px dash / `24` px step).
  - Bottom 55%: wrapped answer in `font` (`34 px`, max 4 lines) when revealed, or completion summary (`"Deck complete"` + rating counts).
- **Action Row (`y = 1232, h = 100`)**:
  - Before reveal: full-width `"Show answer"` button (or `"Restart"` when deck complete).
  - After reveal: 4 equal buttons (`gap = 12`): `("Again", "<1m")`, `("Hard", "6m")`, `("Good", "10m")`, `("Easy", "4d")`.
- **Navigation Row (`y = 1344, h = 92, w = 12 * char_w = 252`)**:
  - `"Back"` at `x = W / 2 - 252 - 8 = 276`, `"Revert"` at `x = W / 2 + 8 = 544`.
