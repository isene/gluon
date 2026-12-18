//! gluon: mail, calendar, tasks and Claude in one terminal app. The Home
//! tab shows unread mail, the agenda and the tasks over a Claude pane
//! (deck); the Mail tab is kastrup and the Calendar tab is tock, all run
//! as libraries; the Tasks tab is scribe on ~/.tasks/todo.hl, or the
//! same file as a board. Ctrl+O moves to
//! the next tab, and Ctrl+A jumps Home and back.

mod bridge;

use crust::{style, Crust, Cursor, Input, Pane};
use std::collections::HashSet;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

const TABS: [&str; 4] = ["Home", "Messages", "Calendar", "Tasks"];
const HOME: usize = 0;
const MAIL: usize = 1;
const CALENDAR: usize = 2;
const TASKS: usize = 3;

/// Claude's CLAUDE.md, written to ~/.gluon once; edits there stay.
const BRIEF: &str = "# gluon's Claude pane

You run in the bottom half of the Home tab of gluon, a terminal app with
four tabs: Home (unread messages, the agenda and the tasks over this
pane), Messages (kastrup), Calendar (tock) and Tasks.

Ctrl+O moves to the next tab, Ctrl+A jumps Home and back, and Ctrl+Z
gives this pane the whole screen and back. When Ctrl+A comes from another
tab, the next prompt starts with an <on-screen> block saying what that
tab showed.

At Home, Tab moves the keys from box to box and on to this pane. Enter
in a box opens its item in its own tab, and Esc there comes back.

Where the user's things are:
- Mail, RSS and chat: kastrup's SQLite database, ~/.kastrup/kastrup.db.
  kastrup:<id> is a row in its messages table. Use the kastrup skill when
  there is one. A draft goes in ~/.kastrup/drafts/, and kastrup lists it
  on +.
- Calendar: tock, in ~/.tock/. gluon has tock's store open, so never
  write to it. Add an event as an .ics file in ~/.tock/incoming/, then
  write its date (YYYY-MM-DD) to ~/.tock/goto: tock imports it within a
  minute and shows that day. tock:<id> is an event; the text pasted after it
  says what it is, since the store cannot be read while gluon runs.
- Tasks: ~/.tasks/todo.hl, a HyperList file indented with tabs. Edit it
  in place; the Tasks tab reads it again each time it is shown. todo:<n>
  is line n of it.

y in a box at Home copies the picked item as kastrup:<id>, tock:<id>
or todo:<n>, with its text. When the user moves from a box to
this pane, the next prompt starts with an <on-screen> block holding the
item that was picked there.

Ctrl+S at Home asks what to do about the unread mail, the calendar and
the tasks, with all three in an <on-screen app=\"gluon\"> block, and with
the steps in ~/.gluon/sweep when that file exists. Number the ideas, and
do the ones the user picks.

Home lists the unread mail in the kastrup views whose keys are in
~/.gluon/views, as \"1 2 3\" (the default), each with its view's key in
the view's colour.

To change a view or make one (\"a view 4 for coaching, dark amber, with
a box for new mail\"):
- A view is a row in the views table of kastrup.db: name, key_binding
  (the key that opens it), filters (JSON), created_at and updated_at (Unix
  seconds). kastrup reads a changed view within five seconds.
- filters, for example: {\"rules\": [{\"field\": \"folder\", \"op\": \"=\",
  \"value\": \"Work\"}], \"top_bg\": \"136\", \"notify\": true}
- All rules in a list apply at once. \"branches\": [{\"rules\": [...]}, ...]
  takes a message that any one branch takes.
- A rule's field is folder, sender, subject, source_id, source_type,
  platform, read or starred. sender and subject take \"a|b|c\": any of the
  words, anywhere, in any case. folder takes op \"=\" or \"like\".
- top_bg is the view's colour, a 256-colour number as a string; dark
  amber is 136.
- \"notify\": true shows a box at the top right for each new unread
  message in the view.
- Turn a loose request into fixed rules once: find the folders, senders
  and subject words in kastrup.db that cover it, say what the view will
  take, then write it. Never judge each message with a model.
- Add the new key to ~/.gluon/views when the user wants it at Home.

This pane sits beside the user's work: answer short.
";

/// The tab names for the first line, the one in view marked.
fn tab_line(active: usize) -> String {
    let mut line = String::from(" ");
    let warn = !SYNC.lock().map(|w| w.is_empty()).unwrap_or(true);
    for (i, name) in TABS.iter().enumerate() {
        // A calendar that cannot sync turns the Calendar name red.
        let (name, colour) = match (i == CALENDAR && warn, i == active) {
            (true, _) => (format!("{name} \u{26a0}"), 196),
            (false, true) => (name.to_string(), 156),
            (false, false) => (name.to_string(), 245),
        };
        if i == active {
            line.push_str(&style::bold(&style::fg(&name, colour)));
        } else {
            line.push_str(&style::fg(&name, colour));
        }
        line.push_str("  ");
    }
    line.push_str(&BADGE.lock().map(|b| b.clone()).unwrap_or_default());
    line
}

/// The timed sweeps' mark for the top line, empty while they are off.
static BADGE: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// tock's line for a calendar that could not sync, empty while all sync.
static SYNC: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// Keep tock's sync warning for the tab names and Home's bar. True when
/// it changed, so the tab in view is drawn again.
fn set_sync(warn: &str) -> bool {
    let Ok(mut w) = SYNC.lock() else { return false };
    if *w == warn {
        return false;
    }
    *w = warn.to_string();
    true
}

/// Home's bar when it has no note of its own: the calendar that cannot
/// sync, in red, or nothing.
fn sync_note() -> String {
    let warn = SYNC.lock().map(|w| w.clone()).unwrap_or_default();
    if warn.is_empty() {
        return String::new();
    }
    style::fg(&format!(" \u{26a0} Calendar: {warn}"), 196)
}

/// A tab out of view still does its idle work (new mail, scheduled
/// sends, alarms, Claude's answer), with what it draws thrown away so it
/// does not paint over the tab in view. Two dup2 calls a turn; /dev/null
/// stays open.
struct Unseen {
    null: std::fs::File,
    screen: i32,
}

impl Unseen {
    fn new() -> Self {
        let null = std::fs::OpenOptions::new().write(true).open("/dev/null")
            .expect("/dev/null");
        let screen = unsafe { libc::dup(1) };
        Unseen { null, screen }
    }

    fn run<T>(&self, f: impl FnOnce() -> T) -> T {
        std::io::stdout().flush().ok();
        unsafe { libc::dup2(self.null.as_raw_fd(), 1) };
        let out = f();
        std::io::stdout().flush().ok();
        unsafe { libc::dup2(self.screen, 1) };
        out
    }
}

/// The Tasks tab: scribe on the todo file, or the file as a board
/// (Ctrl+B switches).
struct Tasks {
    top: Pane,
    body: Pane,
    bottom: Pane,
    path: PathBuf,
    board: bool,
    /// scribe, opened the first time the tab shows it.
    ed: Option<scribe::App>,
    lanes: Vec<Lane>,
    /// The picked place on the board: lane, column and card in that cell.
    pick: (usize, usize, usize),
}

/// The board's columns, first to last, each with the box it writes in
/// front of a task in todo.hl. A task with no box is to do.
const COLUMNS: [(&str, &str); 4] = [("To do", ""), ("Doing", "[O] "), ("Waiting", "[-] "), ("Done", "[x] ")];

/// A lane of the board: a line at the top level of todo.hl, and its tasks,
/// the lines one level in. Each knows its line in the file.
struct Lane {
    line: usize,
    name: String,
    cards: Vec<Card>,
}

struct Card {
    line: usize,
    text: String,
    col: usize,
}

/// A task's column, from the box in front of it, and the task without it.
fn column_of(task: &str) -> (usize, &str) {
    for (b, c) in [("[_] ", 0), ("[ ] ", 0), ("[O] ", 1), ("[o] ", 1), ("[-] ", 2), ("[x] ", 3), ("[X] ", 3)] {
        if let Some(rest) = task.strip_prefix(b) {
            return (c, rest);
        }
    }
    (0, task)
}

fn depth(line: &str) -> usize {
    line.len() - line.trim_start_matches('\t').len()
}

fn lanes_of(text: &str) -> Vec<Lane> {
    let lines: Vec<&str> = text.lines().collect();
    let Some(top) = lines.iter().filter(|l| !l.trim().is_empty()).map(|l| depth(l)).min() else {
        return Vec::new();
    };
    let mut lanes: Vec<Lane> = Vec::new();
    for (i, l) in lines.iter().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
        if depth(l) == top {
            lanes.push(Lane { line: i, name: l.trim().into(), cards: Vec::new() });
        } else if let (true, Some(lane)) = (depth(l) == top + 1, lanes.last_mut()) {
            let (col, text) = column_of(l.trim_start_matches('\t'));
            lane.cards.push(Card { line: i, text: text.trim_end().into(), col });
        }
    }
    lanes
}

/// Where the item on line `i` ends: after the last line below it that is
/// further in.
fn block_end(lines: &[String], i: usize) -> usize {
    let d = depth(&lines[i]);
    let mut end = i + 1;
    for (j, l) in lines.iter().enumerate().skip(i + 1) {
        if l.trim().is_empty() {
            continue;
        }
        if depth(l) <= d {
            break;
        }
        end = j + 1;
    }
    end
}

/// A task's line with the box of column `col` in front.
fn in_column(line: &str, col: usize) -> String {
    let tabs = depth(line);
    format!("{}{}{}", &line[..tabs], COLUMNS[col].1, column_of(&line[tabs..]).1)
}

/// The task on line `line`, with what is under it, moved to the end of the
/// lane on line `lane`.
fn to_lane(lines: &mut Vec<String>, line: usize, lane: usize) {
    let end = block_end(lines, line);
    let block: Vec<String> = lines.drain(line..end).collect();
    let lane = if lane > line { lane - block.len() } else { lane };
    let at = block_end(lines, lane);
    lines.splice(at..at, block);
}

/// The file with `f` done to its lines. Written in place, so a link or the
/// file's permissions stay.
fn rewrite(path: &Path, f: impl FnOnce(&mut Vec<String>)) {
    let Ok(text) = std::fs::read_to_string(path) else { return };
    let mut lines: Vec<String> = text.lines().map(String::from).collect();
    f(&mut lines);
    let mut out = lines.join("\n");
    if text.ends_with('\n') {
        out.push('\n');
    }
    let _ = std::fs::write(path, out);
}

/// `s` in at most `n` lines of `w` columns, broken at spaces.
fn wrap(s: &str, w: usize, n: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    for word in s.split_whitespace() {
        if !cur.is_empty() && crust::display_width(&cur) + 1 + crust::display_width(word) > w {
            out.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(word);
    }
    out.push(cur);
    if out.len() > n {
        out.truncate(n);
        out[n - 1].push_str(" …");
    }
    out.into_iter().map(|l| if crust::display_width(&l) > w { crust::truncate_ansi(&l, w) } else { l }).collect()
}

/// `s` cut or filled with spaces to `w` columns.
fn pad(s: &str, w: usize) -> String {
    // truncate_ansi ends with a reset, which would end a background before
    // the filling spaces: a shaded card would stop at its text.
    let t = if crust::display_width(s) > w { crust::truncate_ansi(s, w) } else { s.to_string() };
    let n = w.saturating_sub(crust::display_width(&t));
    t + &" ".repeat(n)
}

impl Tasks {
    fn new(home: &Path) -> Self {
        let mut t = Tasks {
            top: Pane::new(1, 1, 1, 1, 255, 236),
            body: Pane::new(1, 2, 1, 1, 255, 0),
            bottom: Pane::new(1, 3, 1, 1, 252, 236),
            path: home.join(".tasks").join("todo.hl"),
            board: false,
            ed: None,
            lanes: Vec::new(),
            pick: (0, 0, 0),
        };
        t.layout();
        t
    }

    fn layout(&mut self) {
        let (cols, rows) = Crust::terminal_size();
        self.top = Pane::new(1, 1, cols, 1, 255, 236);
        self.body = Pane::new(2, 2, cols.saturating_sub(2), rows.saturating_sub(2), 255, 0);
        self.body.scroll = true;
        self.bottom = Pane::new(1, rows, cols, 1, 252, 236);
    }

    /// scribe on the task list, at `line` (0 leaves the cursor where it
    /// was, or where scribe's session has it).
    fn editor(&mut self, line: usize) -> &mut scribe::App {
        if self.ed.is_none() {
            if let Some(dir) = self.path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let mut ed = scribe::App::open(self.path.clone(), line);
            ed.set_tab_line(Some(tab_line(TASKS) + &style::fg("^B board ", 240)));
            self.ed = Some(ed);
        }
        let ed = self.ed.as_mut().expect("opened above");
        ed.goto_line(line);
        ed
    }

    /// scribe at `line`, in view.
    fn edit_at(&mut self, line: usize) {
        self.board = false;
        self.editor(line);
        self.repaint();
    }

    /// Unsaved text is written when the tab goes out of view, so the board
    /// and Home show it.
    fn leave(&mut self) {
        if let (false, Some(ed)) = (self.board, self.ed.as_mut()) {
            ed.save_if_dirty();
        }
    }

    fn repaint(&mut self) {
        if !self.board {
            self.editor(0).repaint();
            return;
        }
        Crust::begin_frame();
        Crust::clear_screen();
        self.layout();
        self.top.say(&tab_line(TASKS));
        self.draw_board();
        self.bottom.say(&style::fg(
            " arrows pick  S-←→ column  S-↑↓ section  e edit  ^B scribe  Ctrl+O next tab  Ctrl+A Home  Q quit",
            245,
        ));
        Crust::end_frame();
    }

    /// The lanes over each other, the columns side by side, and the
    /// picked card kept in view.
    fn draw_board(&mut self) {
        self.lanes = lanes_of(&std::fs::read_to_string(&self.path).unwrap_or_default());
        let n = COLUMNS.len();
        let cw = (self.body.w as usize).saturating_sub(n - 1) / n;
        let mut out = Vec::new();
        let heads: Vec<String> = COLUMNS.iter().enumerate().map(|(c, (name, _))| {
            let k = self.lanes.iter().flat_map(|l| &l.cards).filter(|x| x.col == c).count();
            pad(&format!("{} {}", style::bold(&style::fg(name, 255)), style::fg(&k.to_string(), 240)), cw)
        }).collect();
        out.push(heads.join(" "));
        out.push(vec![style::fg(&"─".repeat(cw), 238); n].join(" "));
        let mut at = 0;
        for (li, lane) in self.lanes.iter().enumerate() {
            let head = style::bold(&style::fg(&format!("▾ {}", lane.name), 156)) + &style::fg(&format!(" {} ", lane.cards.len()), 240);
            let rule = "─".repeat((self.body.w as usize).saturating_sub(crust::display_width(&head)));
            out.push(head + &style::fg(&rule, 237));
            let mut cells: Vec<Vec<String>> = vec![Vec::new(); n];
            for (c, cell) in cells.iter_mut().enumerate() {
                // An empty cell, picked, shows as a slot.
                if self.pick == (li, c, 0) && !lane.cards.iter().any(|x| x.col == c) {
                    at = out.len();
                    cell.push(style::styled(&" ".repeat(cw), None, Some(240), ""));
                }
                // Each card a block of its own shade, a blank row between two.
                for (i, card) in lane.cards.iter().filter(|x| x.col == c).enumerate() {
                    if i > 0 {
                        cell.push(" ".repeat(cw));
                    }
                    let picked = self.pick == (li, c, i);
                    if picked {
                        at = out.len() + cell.len();
                    }
                    let (fg, bg) = match (picked, c == n - 1) {
                        (true, _) => (255, 240),
                        (_, true) => (243, 234),
                        _ => (252, 234),
                    };
                    for line in wrap(&card.text, cw.saturating_sub(2), 3) {
                        cell.push(style::styled(&pad(&format!(" {line}"), cw), Some(fg), Some(bg), ""));
                    }
                }
            }
            let h = cells.iter().map(Vec::len).max().unwrap_or(0).max(1);
            for r in 0..h {
                let row: Vec<String> = cells.iter().map(|cell| cell.get(r).cloned().unwrap_or_else(|| " ".repeat(cw))).collect();
                out.push(row.join(" "));
            }
            out.push(String::new());
        }
        if self.lanes.is_empty() {
            out.push(style::fg(&format!(" No sections in {}. Press e to start it.", self.path.display()), 245));
        }
        let h = self.body.h as usize;
        self.body.set_text(&out.join("\n"));
        if at < self.body.ix + 3 {
            self.body.ix = at.saturating_sub(3);
        } else if at + 3 > self.body.ix + h {
            self.body.ix = (at + 3).saturating_sub(h);
        }
        self.body.full_refresh();
    }

    /// The cards in one cell of the board.
    fn cell(&self, lane: usize, col: usize) -> Vec<&Card> {
        self.lanes.get(lane).map_or(Vec::new(), |l| l.cards.iter().filter(|x| x.col == col).collect())
    }

    fn picked(&self) -> Option<&Card> {
        let (l, c, i) = self.pick;
        self.cell(l, c).get(i).copied()
    }

    /// A key on the board: the arrows pick, the shifted arrows move the
    /// picked task to the next column (its box in todo.hl) or the next
    /// section.
    fn board_key(&mut self, key: &str) {
        let (l, c, i) = self.pick;
        let last = COLUMNS.len() - 1;
        match key {
            "LEFT" | "h" | "RIGHT" | "l" => {
                let c = if key == "LEFT" || key == "h" { c.saturating_sub(1) } else { (c + 1).min(last) };
                self.pick = (l, c, i.min(self.cell(l, c).len().saturating_sub(1)));
            }
            "UP" | "k" if i > 0 => self.pick = (l, c, i - 1),
            "UP" | "k" if l > 0 => self.pick = (l - 1, c, self.cell(l - 1, c).len().saturating_sub(1)),
            "DOWN" | "j" if i + 1 < self.cell(l, c).len() => self.pick = (l, c, i + 1),
            "DOWN" | "j" if l + 1 < self.lanes.len() => self.pick = (l + 1, c, 0),
            "S-LEFT" | "H" | "S-RIGHT" | "L" => {
                let Some(line) = self.picked().map(|x| x.line) else { return };
                let to = if key == "S-LEFT" || key == "H" { c.checked_sub(1) } else { Some(c + 1).filter(|&t| t <= last) };
                let Some(to) = to else { return };
                rewrite(&self.path, |lines| {
                    if let Some(s) = lines.get_mut(line) {
                        *s = in_column(s, to);
                    }
                });
                self.lanes = lanes_of(&std::fs::read_to_string(&self.path).unwrap_or_default());
                let i = self.cell(l, to).iter().position(|x| x.line == line).unwrap_or(0);
                self.pick = (l, to, i);
            }
            "S-UP" | "K" | "S-DOWN" | "J" => {
                let Some(line) = self.picked().map(|x| x.line) else { return };
                let to = if key == "S-UP" || key == "K" { l.checked_sub(1) } else { Some(l + 1).filter(|&t| t < self.lanes.len()) };
                let Some(to) = to else { return };
                let lane = self.lanes[to].line;
                rewrite(&self.path, |lines| to_lane(lines, line, lane));
                self.lanes = lanes_of(&std::fs::read_to_string(&self.path).unwrap_or_default());
                self.pick = (to, c, self.cell(to, c).len().saturating_sub(1));
            }
            "e" | "ENTER" => {
                let line = self.picked().map(|x| x.line).or(self.lanes.get(l).map(|x| x.line)).unwrap_or(0);
                self.edit_at(line + 1);
                return;
            }
            "RESIZE" => {
                self.repaint();
                return;
            }
            _ => return,
        }
        self.draw_board();
    }

    /// For Claude: which file is on screen, and from where.
    fn claude_context(&self) -> String {
        if self.board {
            let at = self.picked().map_or(String::new(), |x| format!(" The picked task is at line {}.", x.line + 1));
            return format!(
                "The task list {} is on screen as a board: its top-level lines are the lanes, the tasks under them \
                 the cards, in To do (no box), Doing ([O]), Waiting ([-]) or Done ([x]).{at} It is HyperList.",
                self.path.display()
            );
        }
        let line = self.ed.as_ref().map_or(1, |e| e.line());
        format!(
            "The task list {} is open in scribe, the cursor on line {line}. It is HyperList.",
            self.path.display()
        )
    }

    /// A key for the tab. True when scribe was quit, so the tab is done.
    fn key(&mut self, key: &str) -> bool {
        if key == "C-B" {
            if self.board {
                self.board = false;
            } else if self.editor(0).save_if_dirty() {
                // A failed write leaves scribe in view, saying why.
                self.board = true;
                self.lanes = lanes_of(&std::fs::read_to_string(&self.path).unwrap_or_default());
                if self.picked().is_none() {
                    let first = self.lanes.iter().enumerate().find_map(|(l, lane)| lane.cards.first().map(|x| (l, x.col)));
                    self.pick = first.map_or((0, 0, 0), |(l, c)| (l, c, 0));
                }
            }
            self.repaint();
            return false;
        }
        if self.board {
            self.board_key(key);
            return false;
        }
        let ed = self.editor(0);
        ed.after_wait(Some(key.into()));
        if ed.running() {
            return false;
        }
        ed.close();
        self.ed = None;
        true
    }
}

/// Claude: deck in ~/.gluon, the same session each time (its id
/// is kept in ~/.gluon/session), so Claude remembers what came before.
fn start_claude(home: &Path) -> Result<deck::app::App, String> {
    let dir = home.join(".gluon");
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let brief = dir.join("CLAUDE.md");
    if !brief.exists() {
        let _ = std::fs::write(&brief, BRIEF);
    }
    let kept = std::fs::read_to_string(dir.join("session")).unwrap_or_default();
    let id = kept.trim();
    // A new session the first time, or when the old one has no transcript
    // (no prompt was ever sent in it).
    let app = if id.is_empty() {
        deck::app::start(None, dir.to_str(), Some("gluon"))?
    } else {
        match deck::app::start(Some(id), None, Some("gluon")) {
            Err(e) if e.starts_with("No ") => deck::app::start(None, dir.to_str(), Some("gluon"))?,
            other => other?,
        }
    };
    keep(home, app.session_id());
    Ok(app)
}

/// Keep the session id in ~/.gluon/session, and tag a new one #gluon.
fn keep(home: &Path, id: &str) {
    let dir = home.join(".gluon");
    let kept = std::fs::read_to_string(dir.join("session")).unwrap_or_default();
    if kept.trim() != id {
        let _ = std::fs::write(dir.join("session"), id);
        bookmark(home, &dir, id);
    }
}

/// Tag Claude's session #gluon in cc-sessions' bookmarks, where
/// fleet and `cc gluon` find it, and take the tag off the session before.
/// Without cc-sessions there is no file, and nothing to do.
fn bookmark(home: &Path, dir: &Path, id: &str) {
    let file = home.join(".cc-sessions/bookmarks.json");
    let Some(mut b) = std::fs::read_to_string(&file)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
    else {
        return;
    };
    let Some(sessions) = b["sessions"].as_object_mut() else { return };
    sessions.retain(|_, e| !e["tags"].as_array().is_some_and(|t| t.len() == 1 && t[0] == "gluon"));
    for e in sessions.values_mut() {
        if let Some(t) = e["tags"].as_array_mut() {
            t.retain(|t| t != "gluon");
        }
    }
    sessions.insert(id.into(), serde_json::json!({ "path": dir, "tags": ["gluon"] }));
    let tmp = file.with_extension("json.tmp");
    if let Ok(text) = serde_json::to_string_pretty(&b) {
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &file);
        }
    }
}

/// Claude, started with gluon. An idle Claude Code process takes about
/// 33 mW, more than the rest of gluon.
enum Claude {
    On(deck::app::App),
    Failed(String),
}

impl Claude {
    fn app(&mut self) -> Option<&mut deck::app::App> {
        match self {
            Claude::On(a) => Some(a),
            _ => None,
        }
    }

    fn start(home: &Path) -> Claude {
        match start_claude(home) {
            Ok(a) => {
                Crust::set_app_identity("gluon");
                Claude::On(a)
            }
            Err(e) => Claude::Failed(e),
        }
    }

    fn running(&self) -> bool {
        match self {
            Claude::On(a) => a.running(),
            _ => true,
        }
    }

    /// A new session, as when ~/.gluon/session is empty, for the day's
    /// first timed sweep: one session kept for weeks makes Claude compact
    /// it again and again. The bookmark moves to it in keep(), and fleet's
    /// open items with a copy of their file. deck ends the old Claude and
    /// gives the terminal back, so the caller draws the screen again.
    fn renew(&mut self, home: &Path) {
        let Claude::On(c) = self else { return };
        let old = c.session_id().to_string();
        if let Claude::On(c) = std::mem::replace(self, Claude::Failed(String::new())) {
            deck::app::finish(c);
        }
        let _ = std::fs::write(home.join(".gluon/session"), "");
        *self = Claude::start(home);
        if let Claude::On(c) = self {
            let open = home.join(".fleet/open");
            let _ = std::fs::copy(open.join(&old), open.join(c.session_id()));
        }
    }
}

/// Home's boxes in Tab order; Claude's pane comes after them.
const BOX_MAIL: usize = 0;
const BOX_AGENDA: usize = 1;
const BOX_TASKS: usize = 2;
const CLAUDE: usize = 3;

/// The most unread messages the mail box lists.
const UNREAD: usize = 100;

/// kastrup's keys for one message, run from the mail box at Home: replies,
/// forward, edit, unsubscribe, triage, chat, attachments, the browser,
/// label, file, react, snooze, hide, star and unsee. Home comes
/// back when the key is done.
const BACK: &[&str] = &["r", "e", "g", "f", "E", "O", "z", "C", "v", "x", "X", "l", "s", "k", "h", "m", "M", "*", "-", "u", "U"];
/// Those whose answer shows in kastrup's own pane, so the Mail tab stays:
/// Claude's answer, chat, and the message's images (V).
const STAY: &[&str] = &["I", "c", "V"];

/// A key from the mail box at Home that needs none of kastrup's screen:
/// star, unsee, and X when it opens the browser with no picker. It puts
/// the message under kastrup's cursor first.
fn quiet_key(mail: &mut kastrup::app::App, id: i64, key: &str) -> bool {
    if !matches!(key, "*" | "-" | "u" | "U" | "X") {
        return false;
    }
    mail.goto_message(id, true);
    key != "X" || mail.browser_opens_at_once()
}

/// A box at Home: a frame with its title in the top edge and rows inside.
/// While it has the keys, one row is picked and the keys show in the
/// bottom edge.
struct Frame {
    x: u16,
    y: u16,
    w: u16,
    h: u16,
    pane: Pane,
    title: String,
    keys: &'static str,
    /// What Enter acts on (none for a rule between days) and the text.
    rows: Vec<(Option<(i64, i64)>, String)>,
    sel: usize,
    top: usize,
    /// The rows changed since they were drawn.
    dirty: bool,
    /// The title and the focus the frame was drawn with.
    drawn: Option<(String, bool)>,
    /// Rows tagged for Claude (t), by their keys, drawn as kastrup draws
    /// a tagged message: a dot in front, the row in the tag colour on a
    /// dark grey.
    tags: HashSet<(i64, i64)>,
    tag_colour: u8,
    /// Drawn in the bridge look: the title and keys alone, the bars are
    /// the picture's.
    bridge: bool,
    /// The keys left out of the bottom edge (Ctrl+Shift+K).
    quiet: bool,
}

/// A tagged row with kastrup's dot in its first cell, when that is empty.
fn tag_dot(row: String, tagged: bool) -> String {
    match row.strip_prefix(' ') {
        Some(rest) if tagged => format!("•{rest}"),
        _ => row,
    }
}

impl Frame {
    fn new(keys: &'static str) -> Self {
        Frame {
            x: 1, y: 1, w: 3, h: 3,
            pane: Pane::new(2, 2, 1, 1, 255, 0),
            title: String::new(),
            keys,
            rows: Vec::new(),
            sel: 0,
            top: 0,
            dirty: true,
            drawn: None,
            tags: HashSet::new(),
            tag_colour: 14,
            bridge: false,
            quiet: false,
        }
    }

    fn place(&mut self, x: u16, y: u16, w: u16, h: u16) {
        (self.x, self.y, self.w, self.h) = (x, y, w.max(5), h.max(3));
        // A column of room inside each side.
        self.pane = Pane::new(x + 2, y + 1, self.w - 4, self.h - 2, 255, 0);
        self.pane.wrap = false;
        self.pane.scroll = false;
        self.drawn = None;
    }

    fn inner(&self) -> usize {
        self.w as usize - 4
    }

    /// The title as the bridge look shows it, and its width in cells.
    fn bridge_title(&self) -> String {
        crust::truncate_ansi(&crust::strip_ansi(&self.title).to_uppercase(), self.inner())
    }

    /// New rows; the picked one stays picked while it is there.
    fn set_rows(&mut self, rows: Vec<(Option<(i64, i64)>, String)>) {
        let was = self.rows.get(self.sel).and_then(|r| r.0);
        let w = self.inner();
        self.rows = rows.into_iter().map(|(k, t)| (k, crust::truncate_ansi(&t, w))).collect();
        if let Some(i) = was.and_then(|k| self.rows.iter().position(|r| r.0 == Some(k))) {
            self.sel = i;
        }
        let keys: HashSet<(i64, i64)> = self.rows.iter().filter_map(|r| r.0).collect();
        self.tags.retain(|t| keys.contains(t));
        self.step(0);
        self.dirty = true;
    }

    /// The pick `d` rows on, past the rules, and kept in view.
    fn step(&mut self, d: isize) {
        if self.rows.is_empty() {
            (self.sel, self.top) = (0, 0);
            return;
        }
        let last = self.rows.len() as isize - 1;
        let dir = if d < 0 { -1 } else { 1 };
        let mut s = (self.sel as isize + d).clamp(0, last);
        while (0..=last).contains(&s) && self.rows[s as usize].0.is_none() {
            s += dir;
        }
        if !(0..=last).contains(&s) {
            s = (self.sel as isize).min(last);
        }
        self.sel = s as usize;
        let h = self.pane.h as usize;
        self.top = self.top.min(self.sel).min(self.rows.len().saturating_sub(h));
        if self.sel >= self.top + h {
            self.top = self.sel + 1 - h;
        }
        self.dirty = true;
    }

    /// Up and Down: one row on, and past either end round to the other.
    fn turn(&mut self, d: isize) {
        let first = self.rows.iter().position(|r| r.0.is_some());
        let last = self.rows.iter().rposition(|r| r.0.is_some());
        match (first, last) {
            (Some(f), Some(l)) if d > 0 && self.sel >= l => self.sel = f,
            (Some(f), Some(l)) if d < 0 && self.sel <= f => self.sel = l,
            _ => return self.step(d),
        }
        self.step(0);
    }

    fn picked(&self) -> Option<(i64, i64)> {
        self.rows.get(self.sel).and_then(|r| r.0)
    }

    /// t: the picked row tagged, or not, and the pick on to the next.
    fn tag(&mut self) {
        if let Some(k) = self.picked() {
            if !self.tags.remove(&k) {
                self.tags.insert(k);
            }
            self.step(1);
        }
    }

    /// The tagged rows, in the order they show.
    fn tagged(&self) -> Vec<(i64, i64)> {
        self.rows.iter().filter_map(|r| r.0).filter(|k| self.tags.contains(k)).collect()
    }

    /// The tagged rows, in the order they show, and no tags left.
    fn take_tags(&mut self) -> Vec<(i64, i64)> {
        let tagged = self.tagged();
        if !self.tags.is_empty() {
            self.tags.clear();
            self.dirty = true;
        }
        tagged
    }

    /// The frame and the rows, each drawn when it changed, or both when
    /// `force`. True when something was drawn.
    fn draw(&mut self, focused: bool, force: bool) -> bool {
        let framed = self.drawn.as_ref().is_some_and(|(t, f)| *t == self.title && *f == focused);
        if !force && framed && !self.dirty {
            return false;
        }
        if force || !framed {
            self.frame(focused);
            self.drawn = Some((self.title.clone(), focused));
        }
        self.dirty = false;
        let text = self.lines(focused);
        show(&mut self.pane, text.join("\n"), force);
        true
    }

    /// The rows in view, as drawn: the picked one on grey when focused.
    fn lines(&self, focused: bool) -> Vec<String> {
        let w = self.inner();
        self.rows.iter().enumerate().skip(self.top).take(self.pane.h as usize)
            .map(|(i, (k, t))| {
                let tagged = k.is_some_and(|k| self.tags.contains(&k));
                let p = tag_dot(crust::strip_ansi(t), tagged);
                let pad = " ".repeat(w.saturating_sub(crust::display_width(&p)));
                if focused && i == self.sel && k.is_some() && tagged {
                    style::fb(&(p + &pad), self.tag_colour, 240)
                } else if focused && i == self.sel && k.is_some() {
                    // Grey under the picked row, its own colours kept.
                    style::under_bg(&(t.clone() + &pad), 238)
                } else if tagged {
                    style::fb(&(p + &pad), self.tag_colour, kastrup::app::TAG_BG)
                } else {
                    t.clone()
                }
            })
            .collect()
    }

    fn frame(&self, focused: bool) {
        if self.bridge {
            return self.frame_bridge(focused);
        }
        let c = if focused { 156 } else { 238 };
        let inner = self.w as usize - 2;
        let edge = |left: &str, text: String, right: &str| {
            let text = crust::truncate_ansi(&text, inner.saturating_sub(2));
            let rest = inner.saturating_sub(1 + crust::display_width(&text));
            style::fg(&format!("{left}─"), c) + &text + &style::fg(&("─".repeat(rest) + right), c)
        };
        let title = if focused { style::bold(&style::fg(&self.title, 255)) } else { style::fg(&self.title, 245) };
        let keys = if focused && !self.quiet { style::fg(self.keys, 245) } else { String::new() };
        let mut s = Cursor::at(self.x, self.y) + &edge("╭", title, "╮");
        // The sides with the margin inside them, so nothing another box
        // drew in that column stays.
        for r in 1..self.h - 1 {
            s += &(Cursor::at(self.x, self.y + r) + &style::fg("│", c) + " ");
            s += &(Cursor::at(self.x + self.w - 2, self.y + r) + " " + &style::fg("│", c));
        }
        s += &(Cursor::at(self.x, self.y + self.h - 1) + &edge("╰", keys, "╯"));
        print!("{s}");
        let _ = std::io::stdout().flush();
    }

    /// The edges blank, the title in the gap the picture leaves in its
    /// bar, and the keys below while the box has them.
    fn frame_bridge(&self, focused: bool) {
        let blank = " ".repeat(self.w as usize);
        let c = if focused { bridge::ORANGE } else { bridge::PERI };
        let mut s = Cursor::at(self.x, self.y) + &blank;
        s += &(Cursor::at(self.x + 2, self.y) + &style::rgb(&self.bridge_title(), Some(c), None, "b"));
        for r in 1..self.h - 1 {
            s += &(Cursor::at(self.x, self.y + r) + "  ");
            s += &(Cursor::at(self.x + self.w - 2, self.y + r) + "  ");
        }
        s += &(Cursor::at(self.x, self.y + self.h - 1) + &blank);
        if focused && !self.quiet {
            s += &(Cursor::at(self.x + 2, self.y + self.h - 1) + &style::fg(&crust::truncate_ansi(self.keys, self.inner()), 245));
        }
        print!("{s}");
        let _ = std::io::stdout().flush();
    }
}

/// True once gluon's binary was rebuilt, so the bar can say so. One
/// readlink each time the bar's text is made (once a minute at most).
fn rebuilt() -> bool {
    std::fs::read_link("/proc/self/exe").is_ok_and(|p| p.to_string_lossy().ends_with(" (deleted)"))
}

/// gluon's version on the bridge look's bottom bar, and its colour: red
/// with RESTART once the binary was rebuilt.
fn bridge_version() -> (String, bridge::Rgb) {
    if rebuilt() {
        (format!(" GLUON {} RESTART ", env!("CARGO_PKG_VERSION")), bridge::RED)
    } else {
        (format!(" GLUON {} ", env!("CARGO_PKG_VERSION")), bridge::ORANGE)
    }
}

/// What Claude, in the pane below Home, is asked on Ctrl+S. The unread
/// messages, the calendar and the task list go with it.
const ASK: &str = "What should I do about the unread mail, the calendar and the tasks attached? Propose at most 8 things: tasks to add, events for the calendar, answers to messages that need one, and follow-ups I may miss (a task waiting on someone, an event to prepare for, mail I sent that got no answer). Leave out newsletters and notices that need nothing. Number them; I will say which to do. End with one short reflection on the days ahead: what matters most in them, and one way to meet it.";

/// What a timed sweep from 18:00 on asks instead.
const EVENING: &str = "Look back on today with the mail, the calendar and the tasks attached, and what we spoke of earlier today. What got done, what should move to tomorrow, and what can I let go? Propose at most 5 things, numbered; I will say which to do. End with one short reflection on the day.";

/// Seconds since 1970.
fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// The times of a timed sweep when ~/.gluon/auto is empty.
const AUTO_TIMES: &str = "09:00 15:00 21:00";

/// Ctrl+S by itself at set times of the day, while ~/.gluon/auto is
/// there; from 18:00 it asks EVENING instead. The file holds the times, and
/// a line that starts with days ("Sat Sun 15:00") gives those days their
/// own. Ctrl+Shift+S moves it to auto.off and
/// back, so they stay. ~/.gluon/auto.last has when the last one ran, so a
/// time that passed while the laptop slept runs once on waking, the same
/// day. Off, none of this runs; on, gluon wakes for it at the times alone.
struct Auto {
    file: PathBuf,
    /// Minutes after midnight, earliest first; none while off.
    times: Vec<i64>,
    /// A day's own times, Sunday first, where a line names the day.
    week: [Option<Vec<i64>>; 7],
    last: i64,
    /// The first time after `last`. A wake compares the clock with it
    /// alone: mktime looks at /etc/localtime on every call.
    next: i64,
}

impl Auto {
    fn load(dir: &Path) -> Auto {
        let file = dir.join(".gluon/auto");
        let last = std::fs::read_to_string(file.with_extension("last"))
            .ok()
            .and_then(|t| t.trim().parse().ok())
            .unwrap_or_else(now);
        let mut auto = Auto { file, times: Vec::new(), week: Default::default(), last, next: i64::MAX };
        auto.read();
        auto
    }

    fn read(&mut self) {
        match std::fs::read_to_string(&self.file) {
            Ok(t) if t.trim().is_empty() => self.parse(AUTO_TIMES),
            Ok(t) => self.parse(&t),
            Err(_) => self.parse(""),
        }
        self.plan();
        if let Ok(mut b) = BADGE.lock() {
            *b = self.badge();
        }
    }

    /// "09:00 15:00 21:00" for every day, and "Sat Sun 15:00" for those
    /// days alone; a day line with no times leaves that day out.
    fn parse(&mut self, text: &str) {
        self.times.clear();
        self.week = Default::default();
        for line in text.lines() {
            let words: Vec<&str> = line.split_whitespace().collect();
            let days: Vec<usize> = words.iter().map_while(|w| day_of(w)).collect();
            let times = times_of(&words[days.len()..].join(" "));
            if days.is_empty() {
                self.times.extend(times);
            } else {
                for d in days {
                    self.week[d] = Some(times.clone());
                }
            }
        }
        self.times.sort();
        self.times.dedup();
    }

    fn on(&self) -> bool {
        !self.times.is_empty() || self.week.iter().any(Option::is_some)
    }

    /// The times on the day of `t`.
    fn day(&self, t: i64) -> &[i64] {
        self.week[weekday(t)].as_deref().unwrap_or(&self.times)
    }

    /// Ctrl+Shift+S. Turned on, only the times still to come run.
    fn toggle(&mut self) {
        let off = self.file.with_extension("off");
        if !self.on() {
            if std::fs::rename(&off, &self.file).is_err() {
                let _ = std::fs::write(&self.file, format!("{AUTO_TIMES}\n"));
            }
            self.done(now());
        } else {
            let _ = std::fs::rename(&self.file, &off);
        }
        self.read();
    }

    fn plan(&mut self) {
        let l = self.last;
        // Noon of each of the next eight days, so a clock change keeps the day.
        let noon = at(l, 720);
        let next = (0..8)
            .map(|d| noon + d * 86400)
            .find_map(|n| self.day(n).iter().map(|&m| at(n, m)).filter(|&s| s > l).min());
        self.next = next.unwrap_or(i64::MAX);
    }

    /// Seconds until the next time, for the main loop's wait.
    fn wait(&self, t: i64) -> u64 {
        (self.next - t).clamp(1, 86400) as u64
    }

    /// The latest of today's times that has passed and not run yet.
    fn due(&mut self, t: i64) -> Option<i64> {
        if t < self.next {
            return None;
        }
        let due = self.day(t).iter().map(|&m| at(t, m)).filter(|&s| s <= t && s > self.last).max();
        if due.is_none() {
            // A time missed on an earlier day is not caught up.
            self.last = self.last.max(at(t, 0) - 1);
            self.plan();
        }
        due
    }

    /// True when `t`, due now, is the first to run on its day.
    fn first_today(&self, t: i64) -> bool {
        self.last < at(t, 0)
    }

    fn done(&mut self, t: i64) {
        self.last = t;
        self.plan();
        let _ = std::fs::write(self.file.with_extension("last"), format!("{t}\n"));
    }

    /// "09:00 15:00 21:00, Sat Sun 15:00": days with the same times share a part.
    fn list(&self) -> String {
        let mut parts = vec![hm(&self.times)];
        let mut seen: Vec<&Vec<i64>> = Vec::new();
        for d in [1, 2, 3, 4, 5, 6, 0] {
            let Some(ts) = &self.week[d] else { continue };
            if seen.contains(&ts) {
                continue;
            }
            seen.push(ts);
            let days: Vec<&str> =
                [1, 2, 3, 4, 5, 6, 0].into_iter().filter(|&e| self.week[e].as_ref() == Some(ts)).map(|e| DAYS[e]).collect();
            parts.push(format!("{} {}", days.join(" "), if ts.is_empty() { "none".into() } else { hm(ts) }));
        }
        parts.retain(|p| !p.is_empty());
        parts.join(", ")
    }

    fn badge(&self) -> String {
        if !self.on() {
            return String::new();
        }
        style::fg(&format!("◷ ideas {}", self.list()), 136) + "  "
    }
}

/// "09:00 15:00" as minutes after midnight, earliest first.
fn times_of(text: &str) -> Vec<i64> {
    let mut times: Vec<i64> = text
        .split_whitespace()
        .filter_map(|w| {
            let (h, m) = w.split_once(':')?;
            let (h, m) = (h.parse::<i64>().ok()?, m.parse::<i64>().ok()?);
            (h < 24 && m < 60).then_some(h * 60 + m)
        })
        .collect();
    times.sort();
    times.dedup();
    times
}

const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

/// "Sat", "sat" or "Saturday:" as 6; Sunday is 0.
fn day_of(w: &str) -> Option<usize> {
    let w = w.trim_end_matches(':').to_ascii_lowercase();
    if w.len() < 3 {
        return None;
    }
    DAYS.iter().position(|d| w.starts_with(&d.to_ascii_lowercase()))
}

/// [540, 900] as "09:00 15:00".
fn hm(times: &[i64]) -> String {
    times.iter().map(|m| format!("{:02}:{:02}", m / 60, m % 60)).collect::<Vec<_>>().join(" ")
}

/// The day of the week of `t`, local time; Sunday is 0.
fn weekday(t: i64) -> usize {
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&(t as libc::time_t), &mut tm);
        tm.tm_wday as usize
    }
}

/// The time `m` minutes after midnight on the day of `t`, local time.
fn at(t: i64, m: i64) -> i64 {
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&(t as libc::time_t), &mut tm);
        tm.tm_hour = (m / 60) as _;
        tm.tm_min = (m % 60) as _;
        tm.tm_sec = 0;
        tm.tm_isdst = -1;
        libc::mktime(&mut tm) as i64
    }
}

/// What a key in one of Home's boxes asks of the rest of gluon.
enum Act {
    /// Message `id` opened in the Mail tab, then the key, if any, for it.
    Mail(i64, Option<String>),
    /// Messages for kastrup to mark read, and to delete.
    Purge(Vec<i64>, Vec<i64>),
    /// The invite in a mail accepted (a in the mail box).
    Accept(i64),
    /// A message tagged in kastrup (t in the mail box), or not, so s and
    /// kastrup's other keys act on every tagged message.
    Tag(i64, bool),
    /// The Calendar on an event, by its id and start.
    Event(i64, i64),
    /// The guests of an event (I), asked in the Calendar, then Home.
    Guests(i64, i64),
    /// The meeting of an event opened (J), by its id and start.
    Join(i64, i64),
    /// A mail about an event (r) to its organizer, the guests in Cc.
    Reply(i64, i64),
    /// The task list in the editor, at a line.
    Edit(i64),
    /// Items in the boxes, by the box, the id and the start: the tagged
    /// ones, or else the picked one, for Claude when the keys went from a
    /// box to it.
    Context(Vec<(usize, i64, i64)>, bool),
    /// The picked item, for the clipboard: its reference (y), or all of
    /// it (Ctrl+Y).
    Copy(usize, i64, i64, bool),
    /// kastrup's + in the Mail tab: the drafts, postponed and scheduled
    /// messages, or a new one.
    Compose,
}

/// Claude's name at the left of its bar, bright while it has the keys.
fn claude_label(focused: bool) -> String {
    if focused { style::bold(&style::fg(" ▸ Claude", 156)) } else { style::fg(" Claude", 240) }
}

/// The Home tab: boxes for the unread mail in kastrup's views (left), the
/// agenda and the task list (right), and Claude below them, or on the
/// whole screen after Ctrl+Z. Tab moves the keys from box to box and on
/// to Claude.
struct Home {
    bar: Pane,
    boxes: [Frame; 3],
    /// The message picked in the mail box, in the right column while the
    /// mail box has the keys; which one it shows; whether it was shown.
    preview: Frame,
    shown: Option<i64>,
    previewing: bool,
    /// Messages marked read or for deletion (d) in the mail box; they
    /// stay there until <. Then they are purged, and kept out of the box
    /// until kastrup's writer has caught up. A message is marked read the
    /// first time it is browsed (`seen`), and R toggles the mark.
    marked_read: HashSet<i64>,
    seen: HashSet<i64>,
    marked_del: HashSet<i64>,
    purged: HashSet<i64>,
    /// Lines of todo.hl marked for deletion (d in the tasks box), by line
    /// number (from 1) with their text, so < deletes only a line that is
    /// still the same.
    task_del: std::collections::HashMap<usize, String>,
    /// The box with the keys, or CLAUDE.
    focus: usize,
    /// The keys of the views to show, as "1 2 3", in ~/.gluon/views.
    views: PathBuf,
    todo: PathBuf,
    /// What the boxes were made from, so a wake with nothing new draws
    /// nothing: kastrup's database files, the minute, todo.hl's time.
    sig: Option<(u64, u128, u128)>,
    /// kastrup's "↑ Sending to X…" when the mail box was made, if a mail
    /// was on the wire.
    sending: Option<String>,
    /// kastrup's count of drafts and postponed mail.
    drafts: usize,
    /// Mail scheduled to go later: shown apart and quiet.
    later: usize,
    minute: i64,
    mtime: Option<std::time::SystemTime>,
    full: bool,
    /// The right column's owner as last drawn (agenda and tasks, message,
    /// keys); the note on the bar as last drawn.
    right: u8,
    bar_note: String,
    /// What y copied, on the bar until the next key.
    note: String,
    /// The keys (?), in the right column while open.
    help: Frame,
    helping: bool,
    /// Events in the agenda with a meeting link, which J opens.
    joinable: HashSet<(i64, i64)>,
    /// The tasks parked on a meeting in todo.hl's Waiting part, as
    /// (meeting, row), shown under today's events of that name.
    parked: Vec<(String, String)>,
    /// The mail box lists the oldest first (i turns it, as in kastrup).
    oldest: bool,
    /// The bridge look (Ctrl+Shift+B), on while ~/.gluon/bridge exists,
    /// and the text spans its top and bottom bars leave open.
    bridge: Option<bridge::Bridge>,
    bridge_file: PathBuf,
    /// The boxes' keys are hidden while this file exists.
    nokeys: PathBuf,
    /// The matrix look: the bridge in green through glass's tint, and
    /// deck's Matrix decode on (~/.gluon/bridge holds "matrix").
    matrix: bool,
    top_spans: Vec<(u16, u16)>,
    foot_spans: Vec<(u16, u16)>,
}

impl Home {
    fn new(home: &Path) -> Self {
        let mut h = Home {
            bar: Pane::new(1, 1, 1, 1, 255, 236),
            boxes: [
                Frame::new(" Enter opens · R/A read · d delete · < clears · t tags · ? keys "),
                Frame::new(" Enter opens · I guests · J joins ▶ · r mails · t tags · y/^Y copies · ? keys "),
                Frame::new(" Enter edits · x done · d/< delete · t tags · y/^Y copies · ? keys "),
            ],
            preview: Frame::new(""),
            shown: None,
            previewing: false,
            marked_read: HashSet::new(),
            seen: HashSet::new(),
            marked_del: HashSet::new(),
            purged: HashSet::new(),
            task_del: Default::default(),
            focus: CLAUDE,
            views: home.join(".gluon").join("views"),
            todo: home.join(".tasks").join("todo.hl"),
            sig: None,
            sending: None,
            drafts: 0,
            later: 0,
            minute: 0,
            mtime: None,
            full: false,
            right: 0,
            bar_note: String::new(),
            note: String::new(),
            help: Frame::new(" Esc or ? closes "),
            helping: false,
            joinable: HashSet::new(),
            parked: Vec::new(),
            oldest: false,
            bridge: None,
            bridge_file: home.join(".gluon").join("bridge"),
            nokeys: home.join(".gluon").join("nokeys"),
            matrix: false,
            top_spans: Vec::new(),
            foot_spans: Vec::new(),
        };
        let quiet = h.nokeys.exists();
        for b in &mut h.boxes {
            b.quiet = quiet;
        }
        if h.bridge_file.exists() {
            h.bridge = bridge::Bridge::new();
            h.matrix = h.bridge.is_some() && bridge::is_matrix(&h.bridge_file);
            if h.matrix {
                print!("{}", style::tint_seq(Some(bridge::MATRIX)));
            }
        }
        h.layout();
        h
    }

    /// Ctrl+Shift+B: the next look, kept for the next start. Plain, then
    /// the bridge, then the matrix look (the bridge in green through
    /// glass's tint, with deck's decode on), then plain again.
    fn cycle_look(&mut self) {
        if self.matrix {
            self.matrix = false;
            print!("{}", style::tint_seq(None));
            if let Some(mut b) = self.bridge.take() {
                b.hide();
            }
            let _ = std::fs::remove_file(&self.bridge_file);
            self.note = " The plain look".into();
        } else if let Some(mut b) = self.bridge.take() {
            // The picture goes up again after the tint, so it is green too.
            b.hide();
            self.matrix = true;
            print!("{}", style::tint_seq(Some(bridge::MATRIX)));
            self.bridge = bridge::Bridge::new();
            let _ = std::fs::write(&self.bridge_file, "matrix");
            self.note = " The matrix look, green in glass; Ctrl+Shift+B goes back to plain".into();
        } else if let Some(b) = bridge::Bridge::new() {
            self.bridge = Some(b);
            let _ = std::fs::write(&self.bridge_file, "");
            self.note = " The bridge look; Ctrl+Shift+B for the matrix look".into();
        } else {
            self.note = " The bridge look needs a terminal that shows pictures, as glass or kitty".into();
        }
    }

    /// Ctrl+Shift+K: the keys in the boxes' bottom edges, or not, kept
    /// for the next start.
    fn toggle_keys(&mut self) {
        let quiet = !self.boxes[0].quiet;
        for b in &mut self.boxes {
            b.quiet = quiet;
        }
        self.note = if quiet {
            let _ = std::fs::write(&self.nokeys, "");
            " The keys hidden; Ctrl+Shift+K shows them, ? lists them".into()
        } else {
            let _ = std::fs::remove_file(&self.nokeys);
            " The keys shown".into()
        };
    }

    /// The picture down, when another tab or Claude takes the screen.
    fn hide_bridge(&mut self) {
        if let Some(b) = &mut self.bridge {
            b.hide();
        }
    }

    /// Rows above Claude: the bar and three fifths of the rest for the
    /// boxes.
    fn split() -> (u16, u16) {
        let (_, rows) = Crust::terminal_size();
        let top = (rows.saturating_sub(1) * 3 / 5).max(6);
        (top + 1, rows.saturating_sub(top + 1))
    }

    /// Claude's place below the boxes, as deck takes it: (the row above,
    /// rows, columns left of it). The bridge look keeps the sidebar beside
    /// it and the bottom bar under it.
    fn claude_area(&self) -> (u16, u16, u16) {
        let (top, rows) = Self::split();
        if self.bridge.is_some() {
            (top, rows.saturating_sub(1), bridge::SIDE + 1)
        } else {
            (top, rows, 0)
        }
    }

    fn layout(&mut self) {
        let (cols, _) = Crust::terminal_size();
        let on = self.bridge.is_some();
        // The bridge look keeps the sidebar and a column beside it, and
        // the row of its bottom bar.
        let (x0, h) = if on { (bridge::SIDE + 2, Self::split().0 - 2) } else { (1, Self::split().0 - 1) };
        let room = cols.saturating_sub(x0 - 1);
        let lw = room / 2;
        let rw = room.saturating_sub(lw);
        let ah = h / 2;
        self.bar = Pane::new(1, 1, cols, 1, 255, if on { 0 } else { 236 });
        self.bar.wrap = false;
        self.boxes[BOX_MAIL].place(x0, 2, lw, h);
        self.boxes[BOX_AGENDA].place(x0 + lw, 2, rw, ah);
        self.boxes[BOX_TASKS].place(x0 + lw, 2 + ah, rw, h - ah);
        self.preview.place(x0 + lw, 2, rw, h);
        self.preview.pane.wrap = true;
        self.preview.title = " Message ".into();
        self.shown = None;
        self.help.place(x0 + lw, 2, rw, h);
        self.help.title = " Keys at Home ".into();
        self.help.set_rows(HELP.iter().map(|l| (None, help_row(l))).collect());
        for f in self.boxes.iter_mut().chain([&mut self.preview, &mut self.help]) {
            f.bridge = on;
        }
    }

    /// The item picked in box `b`, its reference on the first line: the
    /// message, the event, or the task with the lines under it.
    fn item(&self, b: usize, id: i64, start: i64, mail: &kastrup::app::App, cal: &tock::app::App) -> String {
        match b {
            BOX_MAIL => {
                let text: String = crust::strip_ansi(&mail.message_text(id, 100)).chars().take(6000).collect();
                format!("kastrup:{id}\n{}\n", text.trim())
            }
            BOX_AGENDA => cal.event_text(id, start),
            _ => task_item(&self.task_lines(), id),
        }
    }

    /// The lines of todo.hl.
    fn task_lines(&self) -> Vec<String> {
        std::fs::read_to_string(&self.todo).unwrap_or_default().lines().map(String::from).collect()
    }

    /// Claude has the keys: its pane is focused.
    fn claude_keys(&self) -> bool {
        self.focus == CLAUDE
    }

    /// Ctrl+S: Claude, below, is asked what to do about the unread mail,
    /// the calendar and the tasks, which go with the question, and gets
    /// the keys for the answer ("do 1 and 3").
    fn ask(&mut self, mail: &kastrup::app::App, cal: &tock::app::App, claude: &mut Claude, question: &str, keys: bool) {
        let Some(c) = claude.app() else { return };
        let file = std::fs::read_to_string(&self.views).unwrap_or_default();
        let unread: Vec<_> = mail
            .unread_in_views(&view_keys(&file), 20)
            .into_iter()
            .filter(|u| !self.purged.contains(&u.id) && !self.marked_del.contains(&u.id))
            .collect();
        let mut seen = format!("Now: {}\n\n# Unread messages\n", clock(now(), "%A %F %H:%M"));
        for u in &unread {
            let text: String = crust::strip_ansi(&mail.message_text(u.id, 100)).chars().take(1500).collect();
            seen += &format!("\n## kastrup:{}\n{}\n", u.id, text.trim());
        }
        // Each event with its id, so Claude needs no tock --agenda to name it.
        seen += "\n# Calendar, the coming 14 days\n";
        let end = at(now(), 0) + 14 * 86400;
        for a in cal.agenda(UNREAD, 100).into_iter().filter(|a| a.start < end) {
            seen += &format!("tock:{} {} {}\n", a.id, clock(a.start, "%a %F"), crust::strip_ansi(&a.text).trim());
        }
        seen += "\n# Mail I sent 5 to 30 days ago that nothing has answered\n";
        for (id, to, subject, time) in mail.unanswered(5, 30, 10) {
            seen += &format!("kastrup:{id} {} to {}: {subject}\n", clock(time, "%a %F"), to.chars().take(80).collect::<String>());
        }
        let tasks: String = std::fs::read_to_string(&self.todo).unwrap_or_default().chars().take(8000).collect();
        seen += &format!("\n# Task list ({})\n{tasks}\n", self.todo.display());
        // ~/.gluon/sweep.sh, when there is one: the user's own facts, which
        // would cost Claude a tool call each. It runs here alone, once per
        // sweep, and gluon waits for it.
        let script = self.views.with_file_name("sweep.sh");
        if let Ok(out) = std::process::Command::new(&script).output() {
            let facts = String::from_utf8_lossy(&out.stdout);
            if !facts.trim().is_empty() {
                seen += &format!("\n# Facts from ~/.gluon/sweep.sh\n{}\n", facts.trim());
            }
        }
        c.attach("gluon", &seen);
        // ~/.gluon/sweep, when there is one: steps of the user's own for
        // Claude to take before it proposes, such as a search elsewhere.
        let sweep = std::fs::read_to_string(self.views.with_file_name("sweep")).unwrap_or_default();
        c.ask(&if sweep.trim().is_empty() { question.to_string() } else { format!("{question}\n\n{}", sweep.trim()) });
        // A timed sweep leaves the keys where they are.
        if !keys {
            return;
        }
        // On the whole screen Claude has the keys already, and its own bar.
        if self.full {
            self.focus = CLAUDE;
        } else {
            self.focus_on(CLAUDE, claude);
        }
    }

    /// The whole tab, after another tab had the screen or it was resized.
    fn repaint(&mut self, mail: &kastrup::app::App, cal: &tock::app::App, claude: &mut Claude) {
        if let (true, Claude::On(c)) = (self.full, &mut *claude) {
            if let Some(b) = &mut self.bridge {
                b.hide();
            }
            c.set_tab_line(Some(tab_line(HOME)));
            c.set_side(None);
            c.set_area(None);
            c.set_focus(true);
            return;
        }
        // One picture: glass showed the cleared screen before Home.
        Crust::begin_frame();
        Crust::clear_screen();
        if let Some(b) = &mut self.bridge {
            b.forget();
        }
        self.layout();
        self.paint(mail, cal, true);
        match claude {
            Claude::On(c) => {
                c.set_tab_line(Some(claude_label(self.claude_keys())));
                c.set_side(self.side_parts());
                c.set_area(Some(self.claude_area()));
                c.set_focus(self.claude_keys());
            }
            other => self.claude_off(other),
        }
        Crust::end_frame();
    }

    /// The sidebar parts beside Claude in the bridge look, for deck to
    /// label with what its status line would say.
    fn side_parts(&self) -> Option<Vec<bridge::Part>> {
        let (_, rows) = Crust::terminal_size();
        self.bridge.as_ref().map(|_| bridge::comms(rows, Self::split().0 - 1, self.claude_keys()))
    }

    /// Claude's rows when it could not start.
    fn claude_off(&self, claude: &Claude) {
        let (top, rows, left) = self.claude_area();
        let (all, _) = Crust::terminal_size();
        let cols = all.saturating_sub(left);
        let why = match claude {
            Claude::Failed(e) => format!("Claude could not start: {e}"),
            _ => String::new(),
        };
        Pane::new(left + 1, top + 1, cols, 1, 255, 236).say(&claude_label(self.claude_keys()));
        Pane::new(left + 2, top + 3, cols.saturating_sub(2), rows.saturating_sub(2), 245, 0).say(&why);
        Cursor::hide();
    }

    /// The keys to box `f`, or to Claude.
    fn focus_on(&mut self, f: usize, claude: &mut Claude) {
        self.focus = f;
        let keys = self.claude_keys();
        match claude {
            Claude::On(c) => {
                c.set_tab_line(Some(claude_label(keys)));
                c.set_side(self.side_parts());
                c.set_focus(keys);
            }
            other => self.claude_off(other),
        }
    }

    /// A key while a box has the keys, or Tab while Claude has them. The
    /// box moves its pick itself; what goes beyond it comes back.
    fn key(&mut self, k: &str, claude: &mut Claude) -> Option<Act> {
        self.note.clear();
        // Any key closes the keys; Esc and ? do nothing else.
        if std::mem::take(&mut self.helping) && matches!(k, "ESC" | "?" | "q") {
            return None;
        }
        match k {
            "+" => return Some(Act::Compose),
            "TAB" | "S-TAB" | "ESC" => {
                let from = self.focus;
                let to = match k {
                    "TAB" => (from + 1) % 4,
                    "S-TAB" => (from + 3) % 4,
                    _ => CLAUDE,
                };
                self.focus_on(to, claude);
                // Claude gets the rows tagged in all three boxes, or else
                // the one picked in the box the keys came from. Esc takes
                // the tags off; after Tab they stay, to show what Claude has.
                if to == CLAUDE && from != CLAUDE {
                    let clear = k == "ESC";
                    let mut items = Vec::new();
                    for (b, f) in self.boxes.iter_mut().enumerate() {
                        let tagged = if clear { f.take_tags() } else { f.tagged() };
                        items.extend(tagged.into_iter().map(|(id, s)| (b, id, s)));
                    }
                    if items.is_empty() {
                        let (id, start) = self.boxes[from].picked()?;
                        items.push((from, id, start));
                    }
                    return Some(Act::Context(items, clear));
                }
            }
            _ => {
                let b = self.boxes.get_mut(self.focus)?;
                let page = b.pane.h as isize;
                let all = b.rows.len() as isize;
                // In the mail box, kastrup's letters act on the picked
                // message, or on the tagged ones; ? is Home's.
                let vi = self.focus != BOX_MAIL;
                match k {
                    "DOWN" => b.turn(1),
                    "UP" => b.turn(-1),
                    "j" if vi => b.turn(1),
                    "k" if vi => b.turn(-1),
                    "t" if !vi => {
                        let (id, _) = b.picked()?;
                        b.tag();
                        return Some(Act::Tag(id, b.tags.contains(&(id, 0))));
                    }
                    "t" => b.tag(),
                    "?" => self.helping = true,
                    "PgDOWN" => b.step(page),
                    "PgUP" => b.step(-page),
                    "HOME" => b.step(-all),
                    "END" => b.step(all),
                    "g" if vi => b.step(-all),
                    "G" if vi => b.step(all),
                    "J" if self.focus == BOX_AGENDA => {
                        let key = b.picked()?;
                        if self.joinable.contains(&key) {
                            return Some(Act::Join(key.0, key.1));
                        }
                        self.note = " No meeting link in this event".into();
                    }
                    // Copied here, never in the Mail tab: going there and
                    // back redraws the whole screen for a line of text.
                    "y" | "C-Y" => {
                        let (id, start) = b.picked()?;
                        return Some(Act::Copy(self.focus, id, start, k == "C-Y"));
                    }
                    // At the end of the message, Space goes on to the next.
                    " " if !vi && self.previewing => {
                        let was = self.preview.pane.ix;
                        self.preview.pane.pagedown();
                        if self.preview.pane.ix == was {
                            b.step(1);
                        }
                    }
                    "S-RIGHT" if !vi && self.previewing => self.preview.pane.pagedown(),
                    // d marks a line for deletion, with the lines under it,
                    // and < deletes them.
                    "d" if self.focus == BOX_TASKS => {
                        let (line, _) = b.picked()?;
                        let lines: Vec<String> = std::fs::read_to_string(&self.todo).unwrap_or_default().lines().map(String::from).collect();
                        let i = line as usize - 1;
                        if i < lines.len() {
                            let on = !self.task_del.contains_key(&(i + 1));
                            for (j, l) in lines.iter().enumerate().take(block_end(&lines, i)).skip(i) {
                                if on {
                                    self.task_del.insert(j + 1, l.clone());
                                } else {
                                    self.task_del.remove(&(j + 1));
                                }
                            }
                        }
                        b.step(1);
                        self.mtime = None;
                    }
                    "<" if self.focus == BOX_TASKS => {
                        let marks = std::mem::take(&mut self.task_del);
                        rewrite(&self.todo, |lines| {
                            let mut n = 0;
                            lines.retain(|l| {
                                n += 1;
                                marks.get(&n) != Some(l)
                            });
                        });
                        self.mtime = None;
                    }
                    // x ticks a task done in todo.hl, or back to do.
                    "x" if self.focus == BOX_TASKS => {
                        let (line, _) = b.picked()?;
                        rewrite(&self.todo, |lines| {
                            let top = lines.iter().filter(|l| !l.trim().is_empty()).map(|l| depth(l)).min().unwrap_or(0);
                            if let Some(s) = lines.get_mut(line as usize - 1).filter(|s| depth(s) > top) {
                                let done = column_of(&s[depth(s)..]).0 == 3;
                                *s = in_column(s, if done { 0 } else { 3 });
                            }
                        });
                        self.mtime = None;
                    }
                    "S-LEFT" if !vi && self.previewing => self.preview.pane.pageup(),
                    "S-DOWN" if !vi && self.previewing => self.preview.pane.linedown(),
                    "S-UP" if !vi && self.previewing => self.preview.pane.lineup(),
                    // As in kastrup: d moves on to the next message.
                    "R" | "d" if !vi => {
                        let (id, _) = b.picked()?;
                        let set = if k == "R" { &mut self.marked_read } else { &mut self.marked_del };
                        if !set.remove(&id) {
                            set.insert(id);
                        }
                        if k == "d" {
                            b.step(1);
                        }
                        self.sig = None;
                    }
                    "i" if !vi => {
                        self.oldest = !self.oldest;
                        self.sig = None;
                    }
                    "a" if !vi && self.focus == BOX_MAIL => {
                        return Some(Act::Accept(b.picked()?.0));
                    }
                    "A" if !vi => {
                        self.marked_read.extend(b.rows.iter().filter_map(|r| r.0.map(|k| k.0)));
                        self.sig = None;
                    }
                    "<" if !vi => {
                        let del: Vec<i64> = self.marked_del.drain().collect();
                        let read: Vec<i64> = self.marked_read.drain().filter(|i| !del.contains(i)).collect();
                        self.purged.extend(del.iter().chain(&read));
                        self.sig = None;
                        return Some(Act::Purge(read, del));
                    }
                    _ => {
                        let (id, start) = b.picked()?;
                        return match (self.focus, k) {
                            (BOX_MAIL, "ENTER") => Some(Act::Mail(id, None)),
                            (BOX_MAIL, _) if BACK.contains(&k) || STAY.contains(&k) => {
                                Some(Act::Mail(id, Some(k.into())))
                            }
                            (BOX_AGENDA, "ENTER") => Some(Act::Event(id, start)),
                            (BOX_AGENDA, "I") => Some(Act::Guests(id, start)),
                            (BOX_AGENDA, "r") => Some(Act::Reply(id, start)),
                            (BOX_TASKS, "ENTER" | "e") => Some(Act::Edit(id)),
                            _ => None,
                        };
                    }
                }
            }
        }
        None
    }

    /// The bar and the boxes, each drawn only when it changed, unless
    /// `force`. True when something was drawn.
    fn paint(&mut self, mail: &kastrup::app::App, cal: &tock::app::App, force: bool) -> bool {
        if self.full {
            return false;
        }
        let mut drew = false;
        let sig = mail.db_signature();
        // A mail on the wire, or else one that failed and waits in the drafts.
        let sending = mail.send_note().or_else(|| mail.unsent_note());
        let (drafts, later) = (mail.draft_count(), mail.scheduled_count());
        if force || self.sig != Some(sig) || sending != self.sending || (drafts, later) != (self.drafts, self.later) {
            self.sig = Some(sig);
            self.sending = sending;
            self.drafts = drafts;
            self.later = later;
            self.load_mail(mail);
        }
        // The tasks first, as the agenda shows the ones parked on a meeting.
        let mtime = std::fs::metadata(&self.todo).and_then(|m| m.modified()).ok();
        if force || mtime != self.mtime {
            self.mtime = mtime;
            let parked = std::mem::take(&mut self.parked);
            self.load_tasks();
            if self.parked != parked {
                self.load_agenda(cal);
            }
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let relabel = force || now / 60 != self.minute || self.note != self.bar_note;
        if relabel && self.bridge.is_some() {
            if now / 60 != self.minute {
                self.load_agenda(cal);
            }
            self.minute = now / 60;
            self.bar_note = self.note.clone();
            let line = self.bridge_bars(now);
            drew |= show(&mut self.bar, line, force);
        } else if relabel {
            if now / 60 != self.minute {
                self.load_agenda(cal);
            }
            self.minute = now / 60;
            let cols = self.bar.w as usize;
            let version = format!("gluon {} ", env!("CARGO_PKG_VERSION"));
            // Amber when old, as in kastrup and tock.
            let version = if rebuilt() {
                style::bold(&style::fg(&(version + "is old: restart "), 208))
            } else {
                style::fg(&version, 245)
            };
            let right = style::fg(&format!("{} · ", clock(now, "%a %e %b, week %V")), 245) + &version;
            self.bar_note = self.note.clone();
            let tabs = tab_line(HOME);
            let fit = cols.saturating_sub(crust::display_width(&tabs) + crust::display_width(&right) + 1);
            let note = if self.note.is_empty() { sync_note() } else { style::fg(&self.note, 156) };
            let left = tabs + &crust::truncate_ansi(&note, fit);
            let room = cols.saturating_sub(crust::display_width(&left) + crust::display_width(&right));
            drew |= show(&mut self.bar, format!("{left}{}{right}", " ".repeat(room)), force);
        }
        // While the mail box has the keys, the picked message takes the
        // place of the agenda and the tasks; with no message, they stay.
        let focus = self.focus;
        let keys = |i: usize| focus == i;
        let preview = keys(BOX_MAIL) && self.boxes[BOX_MAIL].picked().is_some();
        if let (true, Some((id, _))) = (preview, self.boxes[BOX_MAIL].picked()) {
            if self.seen.insert(id) {
                self.marked_read.insert(id);
                self.load_mail(mail);
            }
        }
        let right = if self.helping { 2 } else { preview as u8 };
        let swap = right != self.right;
        self.right = right;
        self.previewing = preview;
        let keys = [keys(BOX_MAIL), keys(BOX_AGENDA), keys(BOX_TASKS)];
        drew |= self.boxes[BOX_MAIL].draw(keys[BOX_MAIL], force);
        if self.helping {
            drew |= self.help.draw(true, force || swap);
        } else if preview {
            drew |= self.draw_preview(mail, force || swap);
        } else {
            for i in [BOX_AGENDA, BOX_TASKS] {
                drew |= self.boxes[i].draw(keys[i], force || swap);
            }
        }
        if self.bridge.is_some() {
            drew |= self.paint_bridge(now, relabel);
        }
        drew
    }

    /// The top bar's text in the bridge look: the note after the corner,
    /// the stardate (the year and its day) at the right; and the bottom
    /// bar's, gluon and its version. Their spans go to the picture.
    fn bridge_bars(&mut self, now: i64) -> String {
        let cols = self.bar.w;
        // Black on the bar's orange, so the bar stays whole under the text.
        let badge = crust::strip_ansi(&BADGE.lock().map(|b| b.clone()).unwrap_or_default());
        let right = bridge::on_bar(&format!(" {badge}STARDATE {} ", clock(now, "%Y.%j")), bridge::ORANGE);
        let rw = crust::display_width(&right) as u16;
        let rc = cols.saturating_sub(3 + rw);
        let nc = bridge::SIDE + 2;
        let warn = sync_note();
        let note = if self.note.trim().is_empty() { warn.as_str() } else { self.note.trim() };
        let note = if note.is_empty() {
            String::new()
        } else {
            bar_text(note, rc.saturating_sub(nc + 2) as usize)
        };
        let nw = crust::display_width(&note) as u16;
        self.top_spans = [(nc, nw), (rc, rw)].into_iter().filter(|s| s.1 > 0).collect();
        let foot = bridge_version().0;
        self.foot_spans = vec![(cols.saturating_sub(3 + foot.len() as u16), foot.len() as u16)];
        let gap = rc.saturating_sub(nc + nw) as usize;
        format!("{}{note}{}{right}", " ".repeat(nc as usize), " ".repeat(gap))
    }

    /// The picture, sent when what it shows changed, and the sidebar's
    /// labels and the bottom bar's text, written with the top bar.
    fn paint_bridge(&mut self, now: i64, relabel: bool) -> bool {
        let (cols, rows) = Crust::terminal_size();
        let mid = Self::split().0 - 1;
        let focus = self.focus;
        let mut frames = vec![(&self.boxes[BOX_MAIL], focus == BOX_MAIL)];
        match self.right {
            2 => frames.push((&self.help, true)),
            1 => frames.push((&self.preview, false)),
            _ => frames.extend([(&self.boxes[BOX_AGENDA], focus == BOX_AGENDA), (&self.boxes[BOX_TASKS], focus == BOX_TASKS)]),
        }
        let heads: Vec<bridge::Head> = frames
            .iter()
            .map(|(f, focused)| bridge::Head {
                row: f.y - 1,
                col: f.x - 1,
                cols: f.w,
                title: crust::display_width(&f.bridge_title()) as u16,
                focused: *focused,
            })
            .collect();
        let plan = bridge::plan(cols, rows, mid, focus.min(3), &heads, &self.top_spans, &self.foot_spans);
        let labels = bridge::labels(&plan, &clock(now, "%H:%M"));
        let Some(b) = &mut self.bridge else { return false };
        let sent = b.show(plan);
        if sent || relabel {
            let (version, colour) = bridge_version();
            let foot: String = self.foot_spans.iter().map(|&(c, _)| {
                Cursor::at(c + 1, mid + 1) + &bridge::on_bar(&version, colour)
            }).collect();
            print!("{labels}{foot}");
            let _ = std::io::stdout().flush();
        }
        sent || relabel
    }

    /// The picked message, read again when the pick moved (kastrup keeps
    /// it unread), and drawn whole when `force`.
    fn draw_preview(&mut self, mail: &kastrup::app::App, force: bool) -> bool {
        let id = self.boxes[BOX_MAIL].picked().map(|k| k.0);
        if !force && id == self.shown {
            return false;
        }
        let p = &mut self.preview;
        if force {
            p.frame(false);
        }
        if id != self.shown {
            let text = id.map_or(String::new(), |i| mail.message_text(i, p.pane.w as usize));
            p.pane.set_text(&text);
            p.pane.ix = 0;
            self.shown = id;
        }
        p.pane.full_refresh();
        true
    }

    /// The unread messages in the views, newest first (or oldest), each with its view's
    /// key in the view's colour.
    fn load_mail(&mut self, mail: &kastrup::app::App) {
        let file = std::fs::read_to_string(&self.views).unwrap_or_default();
        let keys = view_keys(&file);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let today = clock(now, "%F");
        let mut list = mail.unread_in_views(&keys, UNREAD);
        self.purged.retain(|id| list.iter().any(|u| u.id == *id));
        list.retain(|u| !self.purged.contains(&u.id));
        if self.oldest {
            list.reverse();
        }
        let more = if list.len() == UNREAD { "+" } else { "" };
        let mut rows = Vec::new();
        if list.is_empty() {
            rows.push((None, style::fg(&format!(" Nothing unread in views {}", keys.join(" ")), 240)));
        }
        for u in &list {
            let when = clock(u.time, if clock(u.time, "%F") == today { "%H:%M" } else { "%e %b" });
            // kastrup's colours: dark red for deletion, grey for read, and
            // else the colour of the message's kind.
            let (mark, c) = if self.marked_del.contains(&u.id) {
                (style::fg("D", 88), 88)
            } else if self.marked_read.contains(&u.id) {
                (style::fg("R", 245), 240)
            } else {
                (" ".into(), u.kind)
            };
            let from = crust::truncate_ansi(&plain(&u.from), 18);
            let pad = " ".repeat(18usize.saturating_sub(crust::display_width(&from)));
            let line = format!(
                "{}{mark}{} {when:>6} {} {}  {}",
                style::styled(&format!(" {} ", u.view), Some(255), Some(u.colour), ""),
                u.flag,
                style::fg(&u.icon, u.kind),
                style::fg(&(from + &pad), c),
                style::fg(&plain(&u.subject), c),
            );
            rows.push((Some((u.id, 0)), line));
        }
        let r = list.iter().filter(|u| self.marked_read.contains(&u.id) && !self.marked_del.contains(&u.id)).count();
        let d = list.iter().filter(|u| self.marked_del.contains(&u.id)).count();
        let marks: String = [("R", r), ("D", d)].iter().filter(|m| m.1 > 0).map(|(k, n)| format!(" · {k} {n}")).collect();
        let colour = mail.tag_colour();
        self.boxes.iter_mut().for_each(|b| b.tag_colour = colour);
        let b = &mut self.boxes[BOX_MAIL];
        b.tags = list.iter().filter(|u| mail.is_tagged(u.id)).map(|u| (u.id, 0)).collect();
        let order = if self.oldest { " · oldest first" } else { "" };
        let sending = self.sending.as_ref().map_or(String::new(), |n| format!(" · {n}"));
        let unread = if list.is_empty() { String::new() } else { format!(" · U {}{more}", list.len()) };
        b.title = format!(" Messages{unread}{marks}{}{order}{sending}{} ", drafts_label(self.drafts), later_label(self.later));
        b.set_rows(rows);
    }

    /// The coming 30 days, with a rule between one day and the next. An
    /// event J can join has a green ▶ in front, and an event today has the
    /// tasks parked on it under it.
    fn load_agenda(&mut self, cal: &tock::app::App) {
        let b = &mut self.boxes[BOX_AGENDA];
        let w = b.inner();
        let mut rows = Vec::new();
        self.joinable.clear();
        let tomorrow = at(now(), 24 * 60);
        for a in cal.agenda(UNREAD, w) {
            if a.new_day && !rows.is_empty() {
                rows.push((None, style::fg(&"─".repeat(w), 237)));
            }
            let mut parked = Vec::new();
            if a.start < tomorrow && !self.parked.is_empty() {
                let title = crust::strip_ansi(&a.text).to_lowercase();
                for (_, row) in self.parked.iter().filter(|(m, _)| title.contains(m.as_str())) {
                    parked.push((None, style::fg(&format!("   ↳ {row}"), 180)));
                }
            }
            let text = match (a.join, a.text.strip_prefix(' ')) {
                (true, Some(rest)) => style::fg("▶", 78) + rest,
                _ => a.text,
            };
            if a.join {
                self.joinable.insert((a.id, a.start));
            }
            rows.push((Some((a.id, a.start)), text));
            rows.extend(parked);
        }
        if rows.is_empty() {
            rows.push((None, style::fg("  Nothing in the next 30 days", 240)));
        }
        b.title = " Agenda ".into();
        b.set_rows(rows);
    }

    /// The task list, coloured as HyperList, one row per line of the file.
    /// A line marked for deletion shows a D, in kastrup's dark red.
    fn load_tasks(&mut self) {
        let text = std::fs::read_to_string(&self.todo).unwrap_or_default();
        self.parked = parked(&text);
        let lines: Vec<&str> = text.lines().collect();
        self.task_del.retain(|n, l| lines.get(n - 1) == Some(&l.as_str()));
        let coloured = highlight::highlight_hyperlist(&text, usize::MAX).replace('\t', "   ");
        let mut rows: Vec<_> = coloured.lines().enumerate().map(|(i, l)| {
            let row = if self.task_del.contains_key(&(i + 1)) {
                style::fg(&format!("D{}", crust::strip_ansi(l)), 88)
            } else {
                format!(" {l}")
            };
            // Keyed by the line's text too, so a tag never moves to
            // another task when lines come or go above it.
            (Some((i as i64 + 1, line_key(lines.get(i).unwrap_or(&"")))), row)
        }).collect();
        if rows.is_empty() {
            rows.push((Some((1, 0)), style::fg(" No tasks yet; Enter starts the list", 240)));
        }
        let b = &mut self.boxes[BOX_TASKS];
        b.title = match self.task_del.len() {
            0 => " Tasks ".into(),
            n => format!(" Tasks · D {n} "),
        };
        b.set_rows(rows);
    }
}

/// The kastrup view key `k` opens: Ctrl+digit anywhere, and the digit
/// alone when `bare` (a box at Home has the keys).
fn view_key(k: &str, bare: bool) -> Option<String> {
    let d = k.strip_prefix("C-").unwrap_or(if bare { k } else { "" });
    (d.len() == 1 && d.as_bytes()[0].is_ascii_digit()).then(|| d.to_string())
}

/// The keys at Home, as ? shows them: a heading, then a key and what it
/// does, split at the first two spaces.
const HELP: &[&str] = &[
    "Every box",
    "↑ ↓  pick a row; PgUp, PgDn, Home and End jump",
    "Enter  open it in its tab; Esc comes back",
    "t  tag it; Esc then hands Claude every tagged row",
    "y  copy as kastrup:<id>, tock:<id> or todo:<n>",
    "^Y  copy all of the message or event, or the task and its lines",
    "Tab  the next box; Shift+Tab back; Esc Claude",
    "+  kastrup's drafts, postponed and scheduled mail",
    "Messages",
    "Space  scroll the message, at its end the next one",
    "R A d  mark read or not, all read, for deletion",
    "<  mark the R ones read and delete the D ones",
    "a  accept the invite in the mail (kastrup's invite_accept)",
    "i  oldest first or newest; r f s h * as in kastrup",
    "t  kastrup's tag too, so s files every tagged message",
    "v V  the attachments; the images, in the Messages tab",
    "Agenda and Tasks",
    "J  join the meeting of an event marked ▶",
    "I  the guests of an event: invite, take off",
    "r  a mail to the organizer of an event, the guests in Cc",
    "x d <  tick a task done; mark it for deletion; delete",
    "e  open the task list in scribe at that line",
    "Anywhere at Home",
    "^S  ideas from Claude     ^Z  Claude on the whole screen",
    "^A  back to the last tab  ^O  the next tab",
    "0-9  that kastrup view in the Messages tab; ^0-9 from anywhere",
    "^⇧C ^⇧T  the Calendar, the Tasks, from anywhere",
    "^⇧S  ^S by itself at the times in ~/.gluon/auto",
    "^⇧B  the bridge look, in glass or kitty",
    "^⇧K  the keys in the boxes' edges, or not",
    "^L  draw it all again     Q   quit",
];

/// One line of HELP: a heading in bold, a key in green and the rest grey.
fn help_row(l: &str) -> String {
    match l.split_once("  ") {
        _ if l.is_empty() => String::new(),
        None => style::bold(&style::fg(l, 255)),
        Some((k, rest)) => format!(" {} {}", style::fg(&format!("{k:<10}"), 156), style::fg(rest, 250)),
    }
}

/// Task `n` of todo.hl (from 1) and the lines under it, as in the file.
fn task_block(lines: &[String], n: i64) -> &[String] {
    let i = (n - 1).max(0) as usize;
    match lines.get(i) {
        Some(l) if !l.trim().is_empty() => &lines[i..block_end(lines, i)],
        _ => &[],
    }
}

/// Task `n` for Claude: "todo:<n> text", then the lines under it.
fn task_item(lines: &[String], n: i64) -> String {
    let block = task_block(lines, n);
    let Some(first) = block.first() else { return String::new() };
    let mut out = format!("todo:{n} {}\n", first.trim());
    for l in &block[1..] {
        out += &format!("{l}\n");
    }
    out
}

/// Task `n` and the lines under it, moved out to the left (Ctrl+Y).
fn task_copy(lines: &[String], n: i64) -> String {
    let block = task_block(lines, n);
    let d = block.first().map_or(0, |l| depth(l));
    block.iter().map(|l| &l[depth(l).min(d)..]).collect::<Vec<_>>().join("\n")
}

/// The tasks parked on a meeting under the top line "Waiting" of todo.hl,
/// as (meeting in lower case, row). A parked line is
/// `[? who @ meeting] task (since YYYY-MM-DD)`; one with no meeting, or
/// ticked done, is left out.
fn parked(text: &str) -> Vec<(String, String)> {
    let mut waiting = false;
    let mut out = Vec::new();
    for l in text.lines() {
        if depth(l) == 0 && !l.trim().is_empty() {
            waiting = l.trim() == "Waiting";
            continue;
        }
        let Some((cond, task)) = l.trim().strip_prefix("[? ").and_then(|r| r.split_once(']')) else { continue };
        let Some((who, meeting)) = cond.split_once(" @ ") else { continue };
        let task = task.split(" (since ").next().unwrap_or_default().trim();
        if waiting && !meeting.trim().is_empty() {
            out.push((meeting.trim().to_lowercase(), format!("{}: {task}", who.trim())));
        }
    }
    out
}

/// A line of todo.hl as a number, so a tag stays with its text.
fn line_key(l: &str) -> i64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::hash::DefaultHasher::new();
    l.hash(&mut h);
    h.finish() as i64
}

/// The keys of the views in ~/.gluon/views, as "1 2 4"; 1, 2 and 3 when
/// it names none.
fn view_keys(file: &str) -> Vec<&str> {
    let keys: Vec<&str> = file.split(|c: char| c.is_whitespace() || c == ',').filter(|k| !k.is_empty()).collect();
    if keys.is_empty() { vec!["1", "2", "3"] } else { keys }
}

/// A pane's text, drawn when it changed or when `force`.
fn show(p: &mut Pane, text: String, force: bool) -> bool {
    if !force && p.text() == text {
        return false;
    }
    p.set_text(&text);
    if force { p.full_refresh() } else { p.refresh() }
    true
}

/// One line of a sender or subject.
fn plain(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

/// The local time `t` in strftime's format.
fn clock(t: i64, fmt: &str) -> String {
    let Ok(fmt) = std::ffi::CString::new(fmt) else { return String::new() };
    let mut buf = [0u8; 64];
    let n = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&(t as libc::time_t), &mut tm);
        libc::strftime(buf.as_mut_ptr().cast(), buf.len(), fmt.as_ptr(), &tm)
    };
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

fn main() {
    let arg = std::env::args().nth(1).unwrap_or_default();
    if arg == "-h" || arg == "--help" {
        println!("gluon — mail, calendar, tasks and Claude in one terminal app (Fe2O3 suite)");
        println!();
        println!("Usage: gluon");
        println!();
        println!("  Home      boxes for the unread mail in kastrup's views 1-3 (or those in");
        println!("            ~/.gluon/views), the agenda and the tasks, and Claude below them.");
        println!("            Tab moves from box to box; Enter opens the picked item in its tab");
        println!("            (Esc comes back), and kastrup's keys act on a picked message;");
        println!("            one you browse is marked read (R undoes it, A marks all), d");
        println!("            marks it for deletion, and < does both. Ctrl+S asks Claude, below,");
        println!("            what to do about them: tasks to add, events and answers.");
        println!("            Ctrl+Shift+S asks it by itself at the times in ~/.gluon/auto");
        println!("            (09:00, 15:00 and a look back at 21:00 at first), and again to stop;");
        println!("            t tags rows in any box, and Esc hands every tagged row to Claude;");
        println!("            ? shows all the keys at Home");
        println!("  Messages  kastrup, with its own keys and ~/.kastrup/");
        println!("  Calendar  tock, with its own keys and ~/.tock/");
        println!("  Tasks     ~/.tasks/todo.hl in scribe, or as a board (Ctrl+B switches)");
        println!();
        println!("Claude is deck: one Claude Code session that stays, in ~/.gluon/. Ctrl+Z");
        println!("gives it the whole screen and back. Ctrl+O moves to the next tab. Ctrl+A");
        println!("jumps Home with what is on screen, and back. Q ends gluon, except");
        println!("while Claude has the keys; there C-D ends it.");
        return;
    }
    if arg == "-v" || arg == "--version" {
        println!("gluon {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    let dir = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();

    // tock first: its store opens to one program at a time, and it ends
    // the program when another tock has it. Nothing of kastrup has
    // started by then.
    // Neither paints: Home is the first screen drawn.
    let Some(mut cal) = tock::app::start(false) else { return };
    let Some(mut mail) = kastrup::app::start(false) else {
        tock::app::finish(cal);
        return;
    };
    let mut claude = Claude::start(&dir);
    Crust::set_app_identity("gluon");
    let mut auto = Auto::load(&dir);
    mail.set_tab_line(Some(tab_line(MAIL)));
    cal.set_tab_line(Some(tab_line(CALENDAR)));
    cal.set_contacts(mail.contact_lookup());
    let unseen = Unseen::new();
    let mut tasks = Tasks::new(&dir);
    let mut home = Home::new(&dir);
    if let Some(c) = claude.app() {
        c.matrix = home.matrix;
    }
    let mut tab = HOME;
    // Where Ctrl+A at Home goes back to.
    let mut back = MAIL;
    // The tab in view was opened from a box at Home, so Esc goes back.
    let mut from_home = false;
    let mut size = Crust::terminal_size();
    home.repaint(&mail, &cal, &mut claude);

    while mail.running() && cal.running() && claude.running() {
        // Claude's 1 s clock while it works is for its own bar alone.
        let mut wait = match tab {
            MAIL => mail.before_wait().min(unseen.run(|| cal.before_wait())),
            CALENDAR => cal.before_wait().min(unseen.run(|| mail.before_wait())),
            _ => unseen.run(|| mail.before_wait().min(cal.before_wait())),
        };
        // Hidden, deck drops that clock but still wakes to pause an idle
        // Claude.
        if let Claude::On(c) = &claude {
            wait = wait.min(c.before_wait());
        }
        // scribe wakes only to write unsaved text to its recovery file.
        if let Some(w) = tasks.ed.as_ref().and_then(|e| e.before_wait()) {
            wait = wait.min(w);
        }
        // kastrup picks up a finished send in its before_wait; Home shows
        // it now, not after the wait.
        let sent = mail.take_sent();
        if sent.is_some() {
            wait = 0;
        }
        if auto.on() {
            wait = wait.min(auto.wait(now()));
        }
        let mut key = Input::getchr(Some(wait));
        let mut act = None;
        // A timed sweep: Ctrl+S by itself, the keys left where they are.
        if let Some(t) = auto.due(now()) {
            // The day's first starts a fresh session, and the tab in view
            // is drawn again, since deck took the screen for it.
            if auto.first_today(t) && claude.app().is_some() {
                claude.renew(&dir);
                if let Some(c) = claude.app() {
                    c.matrix = home.matrix;
                    c.set_hidden(tab != HOME);
                }
                match tab {
                    MAIL => mail.repaint(),
                    CALENDAR => cal.repaint(),
                    TASKS => tasks.repaint(),
                    _ => home.repaint(&mail, &cal, &mut claude),
                }
            }
            auto.done(t);
            let question = if clock(t, "%H").as_str() >= "18" { EVENING } else { ASK };
            if tab == HOME {
                home.ask(&mail, &cal, &mut claude, question, false);
            } else {
                unseen.run(|| home.ask(&mail, &cal, &mut claude, question, false));
            }
            home.note = format!(" Ideas from Claude, asked at {}", clock(t, "%H:%M"));
        }
        // Ctrl+Shift+S, from anywhere: the timed sweeps on or off, with
        // their mark on every tab's top line.
        if key.as_deref() == Some("C-S-S") {
            auto.toggle();
            home.note = if !auto.on() {
                " Timed ideas off".into()
            } else {
                format!(" Timed ideas on: Ctrl+S by itself at {}", auto.list())
            };
            mail.set_tab_line(Some(tab_line(MAIL)));
            cal.set_tab_line(Some(tab_line(CALENDAR)));
            match tab {
                MAIL => mail.repaint(),
                CALENDAR => cal.repaint(),
                TASKS => tasks.repaint(),
                _ => home.repaint(&mail, &cal, &mut claude),
            }
            continue;
        }
        // While Claude or scribe has the keys, Q and Esc are theirs.
        let to_claude = tab == HOME && (home.full || home.claude_keys()) && matches!(claude, Claude::On(_));
        let typing = to_claude || (tab == TASKS && !tasks.board);
        // Straight to a tab, even while Claude or scribe types: no app here
        // takes Ctrl+digit, Ctrl+Shift+C or Ctrl+Shift+T. A kastrup view
        // opens on Ctrl+digit, or on the digit alone in a box at Home; in
        // the Mail tab kastrup takes the digit as its own key. Alt is
        // glass's.
        let mut view = key.as_deref().and_then(|k| view_key(k, tab == HOME && !typing));
        if tab == MAIL && view.is_some() {
            key = view.take();
        }
        let mut next = match key.as_deref() {
            _ if view.is_some() => Some(MAIL),
            Some("C-S-C") if tab != CALENDAR => Some(CALENDAR),
            Some("C-S-T") if tab != TASKS => Some(TASKS),
            Some("C-O") => Some((tab + 1) % TABS.len()),
            // Q ends gluon. kastrup waits for a send in flight and says so
            // in the Mail tab.
            Some("Q") if !typing => {
                if tab == MAIL { mail.quit() } else { unseen.run(|| mail.quit()) }
                if !mail.running() || tab == MAIL {
                    continue;
                }
                Some(MAIL)
            }
            Some("C-A") if tab == HOME => Some(back),
            Some("C-A") => {
                let seen = match tab {
                    MAIL => mail.claude_context().map(|t| ("kastrup", t)),
                    CALENDAR => Some(("tock", cal.claude_context())),
                    _ => Some(("tasks", tasks.claude_context())),
                };
                if let (Some(c), Some((what, text))) = (claude.app(), seen) {
                    unseen.run(|| c.attach(what, &text));
                }
                Some(HOME)
            }
            // Esc in the tab a box at Home opened goes back Home; kastrup
            // takes it first, to drop the one-message list.
            Some("ESC") if from_home && tab != HOME && !typing => {
                if tab == MAIL {
                    unseen.run(|| mail.leave_message());
                }
                Some(HOME)
            }
            _ => None,
        };
        if next.is_none() {
            match key.as_deref() {
                // deck's reader sends SIGWINCH when Claude's output arrives,
                // so a RESIZE with the size unchanged is for Claude.
                Some("RESIZE") => {
                    let now = Crust::terminal_size();
                    let resized = now != size;
                    size = now;
                    match tab {
                        HOME => {
                            if resized {
                                home.repaint(&mail, &cal, &mut claude);
                            }
                            if let Some(c) = claude.app() {
                                c.after_wait(key);
                            }
                        }
                        _ => {
                            if resized {
                                match tab {
                                    MAIL => mail.after_wait(key),
                                    CALENDAR => cal.after_wait(key),
                                    _ => {
                                        tasks.key("RESIZE");
                                    }
                                }
                            }
                            if let Some(c) = claude.app() {
                                unseen.run(|| c.after_wait(None));
                            }
                        }
                    }
                }
                // Only deck asks for focus reports.
                Some("FOCUS_IN" | "FOCUS_OUT") => {
                    if let Some(c) = claude.app() {
                        if tab == HOME { c.after_wait(key) } else { unseen.run(|| c.after_wait(key)) }
                    }
                }
                Some(k) => match tab {
                    MAIL => mail.after_wait(key),
                    CALENDAR => cal.after_wait(key),
                    TASKS => {
                        if tasks.key(k) {
                            next = Some(HOME);
                        }
                    }
                    _ if k == "C-S" => home.ask(&mail, &cal, &mut claude, ASK, true),
                    // Home and Claude drawn again from the start.
                    _ if k == "C-L" => {
                        home.repaint(&mail, &cal, &mut claude);
                        if let Some(c) = claude.app() {
                            c.after_wait(key);
                        }
                    }
                    _ if k == "C-Z" => {
                        if claude.app().is_some() {
                            home.full = !home.full;
                        }
                        home.repaint(&mail, &cal, &mut claude);
                    }
                    _ if k == "C-S-K" => {
                        home.toggle_keys();
                        home.repaint(&mail, &cal, &mut claude);
                    }
                    _ if k == "C-S-B" => {
                        home.cycle_look();
                        if let Some(c) = claude.app() {
                            c.matrix = home.matrix;
                        }
                        home.repaint(&mail, &cal, &mut claude);
                    }
                    // A box at Home has the keys, or Tab moves them on.
                    _ if !home.full && (!home.claude_keys() || k == "TAB" || k == "S-TAB") => {
                        match home.key(k, &mut claude) {
                            Some(a @ Act::Edit(..)) => (act, next) = (Some(a), Some(TASKS)),
                            // A key that needs none of kastrup's screen runs
                            // off screen, so Home does not flicker.
                            Some(Act::Mail(id, Some(key))) if unseen.run(|| quiet_key(&mut mail, id, &key)) => {
                                unseen.run(|| {
                                    mail.after_wait(Some(key));
                                    mail.leave_message();
                                });
                            }
                            Some(Act::Reply(id, start)) if cal.meeting(id, start).is_none() => {
                                home.note = " Nobody to write to: the event has no organizer or guests".into();
                            }
                            Some(a @ (Act::Mail(..) | Act::Compose | Act::Reply(..))) => (act, next) = (Some(a), Some(MAIL)),
                            Some(a @ (Act::Event(..) | Act::Guests(..))) => (act, next) = (Some(a), Some(CALENDAR)),
                            Some(Act::Purge(read, del)) => unseen.run(|| mail.read_and_delete(read, del)),
                            Some(Act::Tag(id, on)) => mail.tag(id, on),
                            Some(Act::Accept(id)) => home.note = format!(" {}", mail.accept_invite_id(id)),
                            Some(Act::Context(items, clear)) => {
                                for &(_, id, _) in items.iter().filter(|i| clear && i.0 == BOX_MAIL) {
                                    mail.tag(id, false);
                                }
                                let text: Vec<String> = items.iter()
                                    .map(|&(b, id, start)| home.item(b, id, start, &mail, &cal))
                                    .filter(|t| !t.is_empty())
                                    .collect();
                                let mut what: Vec<&str> = items.iter().map(|i| ["kastrup", "tock", "tasks"][i.0]).collect();
                                what.dedup();
                                let head = if items.len() == 1 { "this was picked" } else { "these were tagged" };
                                if let (Some(c), false) = (claude.app(), text.is_empty()) {
                                    c.attach(&what.join(" + "), &format!("At gluon's Home {head}:\n\n{}", text.join("\n")));
                                }
                            }
                            Some(Act::Join(id, start)) => home.note = format!(" {}", unseen.run(|| cal.join(id, start))),
                            Some(Act::Copy(b, id, start, whole)) => {
                                let text = home.item(b, id, start, &mail, &cal);
                                let text = match (whole, b) {
                                    (false, _) => text.lines().next().unwrap_or_default().to_string(),
                                    (true, BOX_TASKS) => task_copy(&home.task_lines(), id),
                                    _ => text.trim_end().to_string(),
                                };
                                if let Some(r) = text.lines().next() {
                                    crust::clipboard_copy(&text, "clipboard");
                                    let more = text.lines().count() - 1;
                                    home.note = match more {
                                        0 => format!(" Copied: {r}"),
                                        n => format!(" Copied: {} and {n} more lines", r.trim()),
                                    };
                                }
                            }
                            None => {}
                        }
                    }
                    _ => {
                        if let Some(c) = claude.app() {
                            c.after_wait(key);
                        }
                    }
                },
                // No key came: every tab gets its idle turn, the hidden ones
                // unseen. A hidden Claude's turn pauses it when idle.
                None => {
                    if tab == MAIL { mail.after_wait(None) } else { unseen.run(|| mail.after_wait(None)) }
                    if tab == CALENDAR { cal.after_wait(None) } else { unseen.run(|| cal.after_wait(None)) }
                    // A calendar that stopped syncing, or synced again:
                    // the tab names and Home's bar say so on every tab.
                    if set_sync(cal.sync_warning().unwrap_or("")) {
                        mail.set_tab_line(Some(tab_line(MAIL)));
                        cal.set_tab_line(Some(tab_line(CALENDAR)));
                        match tab {
                            MAIL => mail.repaint(),
                            CALENDAR => cal.repaint(),
                            TASKS => tasks.repaint(),
                            _ => home.repaint(&mail, &cal, &mut claude),
                        }
                    }
                    if let Some(c) = claude.app() {
                        if tab == HOME { c.after_wait(None) } else { unseen.run(|| c.after_wait(None)) }
                    }
                    if let Some(e) = tasks.ed.as_mut().filter(|e| e.before_wait().is_some()) {
                        if tab == TASKS && !tasks.board { e.after_wait(None) } else { unseen.run(|| e.after_wait(None)) }
                    }
                }
            }
        }
        if let Some(n) = next {
            if tab == TASKS {
                tasks.leave();
            }
            // An image kastrup showed (V) stays on the screen until dropped.
            if tab == MAIL && n != MAIL {
                mail.hide_image();
            }
            if n == HOME {
                back = tab;
            } else if tab == HOME {
                home.hide_bridge();
            }
            from_home = act.is_some();
            tab = n;
            if let Some(c) = claude.app() {
                c.set_hidden(tab != HOME);
            }
            if tab != HOME {
                Cursor::hide();
            }
            match tab {
                MAIL => {
                    // A message from Home goes under kastrup's cursor before
                    // the paint, which would mark the message there read.
                    if let Some(Act::Mail(id, k)) = &act {
                        mail.goto_message(*id, k.is_some());
                    }
                    mail.repaint();
                    // A key for kastrup from a box at Home; those done here
                    // go back Home.
                    // `one`: kastrup shows one message, and lets it go after.
                    let (done, one) = match act {
                        Some(Act::Mail(_, k)) => {
                            let done = k.as_deref().is_some_and(|k| BACK.contains(&k));
                            if k.is_some() {
                                mail.after_wait(k);
                            }
                            (done, true)
                        }
                        // The drafts: kastrup's picker waits for its keys.
                        Some(Act::Compose) => {
                            mail.after_wait(Some("+".into()));
                            (true, false)
                        }
                        // r on a meeting: kastrup's editor, then Home.
                        Some(Act::Reply(id, start)) => {
                            if let Some((organizer, guests, title)) = cal.meeting(id, start) {
                                mail.write_about_meeting(&organizer, &guests, &title);
                            }
                            (true, false)
                        }
                        _ => (false, false),
                    };
                    if let Some(v) = view.take() {
                        mail.after_wait(Some(v));
                    }
                    if done && mail.running() {
                        if one {
                            unseen.run(|| mail.leave_message());
                        }
                        (back, tab, from_home) = (MAIL, HOME, false);
                        if let Some(c) = claude.app() {
                            c.set_hidden(false);
                        }
                        home.repaint(&mail, &cal, &mut claude);
                    }
                }
                CALENDAR => {
                    if let Some(Act::Event(id, start)) = act {
                        cal.show_event(id, start);
                    }
                    // I in the agenda box: tock asks for the guests, then Home.
                    if let Some(Act::Guests(id, start)) = act {
                        cal.show_event(id, start);
                        cal.repaint();
                        cal.after_wait(Some("I".into()));
                        (back, tab, from_home) = (CALENDAR, HOME, false);
                        if let Some(c) = claude.app() {
                            c.set_hidden(false);
                        }
                        home.repaint(&mail, &cal, &mut claude);
                        continue;
                    }
                    // tock checks its goto file and the poller once a
                    // minute; an invite kastrup just accepted shows now.
                    unseen.run(|| cal.after_wait(None));
                    cal.repaint();
                }
                TASKS => match act {
                    Some(Act::Edit(line)) => tasks.edit_at(line as usize),
                    _ => tasks.repaint(),
                },
                _ => home.repaint(&mail, &cal, &mut claude),
            }
            continue;
        }
        // A mail sent from Home: kastrup's "Sent to X", or why it failed,
        // in the bar until the next key, as kastrup shows it in its own.
        if let Some((text, colour)) = sent {
            if tab == HOME {
                home.note = style::fg(&format!(" {text}"), colour);
            }
        }
        // Home's boxes, when their mail, agenda or tasks changed, or when
        // a popup or the editor of Claude's drew over them.
        if tab == HOME {
            let over = claude.app().is_some_and(|c| c.take_overdraw());
            // A ! command or the editor took the whole terminal, and the
            // terminal dropped the picture with the screen it left.
            if over {
                if let Some(b) = &mut home.bridge {
                    b.forget();
                }
            }
            if home.paint(&mail, &cal, over) {
                if let Some(c) = claude.app() {
                    c.place_cursor();
                }
            }
        }
    }

    // A failed write keeps the recovery file.
    if let Some(mut e) = tasks.ed.take() {
        if e.save_if_dirty() {
            e.close();
        }
    }
    home.hide_bridge();
    if home.matrix {
        print!("{}", style::tint_seq(None));
    }
    if let Claude::On(c) = claude {
        keep(&dir, c.session_id());
        deck::app::finish(c);
    }
    tock::app::finish(cal);
    kastrup::app::finish(mail);
}

/// The drafts in the mail box's title, in brackets as in kastrup's top bar,
/// when there are any.
fn drafts_label(n: usize) -> String {
    if n > 0 { format!(" · [{n}]") } else { String::new() }
}

/// Mail scheduled to go later, last in the title and dimmed: it needs
/// nothing from the user, so it must not look like a draft to send.
fn later_label(n: usize) -> String {
    if n > 0 { style::set_fg(240) + &format!(" · {n} later") } else { String::new() }
}

/// A note on the bridge look's orange bar: black, whatever colour the
/// note was given for the plain bar, since green on orange is hard to read.
fn bar_text(note: &str, fit: usize) -> String {
    bridge::on_bar(&crust::truncate_ansi(&format!(" {} ", crust::strip_ansi(note).trim()), fit), bridge::ORANGE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_calendar_that_cannot_sync_shows_on_the_calendar_tab_and_at_home() {
        let warn = "Outlook Work: sign-in expired, press O to sign in again";
        assert!(set_sync(warn));
        assert!(!set_sync(warn), "the same warning draws nothing again");
        assert!(crust::strip_ansi(&tab_line(HOME)).contains("Calendar \u{26a0}"));
        assert_eq!(crust::strip_ansi(&sync_note()), format!(" \u{26a0} Calendar: {warn}"));
        assert!(set_sync(""), "synced again");
        assert!(!crust::strip_ansi(&tab_line(HOME)).contains('\u{26a0}'));
        assert_eq!(sync_note(), "");
    }

    #[test]
    fn drafts_show_only_when_there_are_some() {
        assert_eq!(drafts_label(0), "");
        assert_eq!(drafts_label(2), " · [2]");
        assert_eq!(later_label(0), "");
        assert_eq!(crust::strip_ansi(&later_label(1)), " · 1 later");
    }

    #[test]
    fn a_note_on_the_orange_bar_is_black() {
        let sent = style::fg(" Sent to alice@example.com", 156);
        let bar = bar_text(&sent, 60);
        assert!(!bar.contains("38;5;156"), "the plain bar's green is gone");
        assert_eq!(crust::strip_ansi(&bar), " Sent to alice@example.com ");
    }

    #[test]
    fn a_timed_sweep_runs_once_at_its_time_and_once_after_a_sleep() {
        let day = at(now(), 0);
        let mut auto = Auto { file: PathBuf::from("/nowhere/auto"), times: times_of("15:00 9:00 25:00 soon"), week: Default::default(), last: at(day, 480), next: 0 };
        assert_eq!(auto.times, [540, 900]);
        auto.plan();
        let (nine, three) = (at(day, 540), at(day, 900));
        assert_eq!((auto.due(nine - 60), auto.wait(nine - 60)), (None, 60));
        // Asleep from 08:30 to 11:00: the 09:00 one runs on waking, once.
        assert_eq!(auto.due(nine + 7200), Some(nine));
        // After yesterday's 15:00 it is the day's first: a fresh session.
        auto.last = at(day - 86400, 900);
        assert!(auto.first_today(nine));
        auto.done(nine);
        assert_eq!((auto.due(nine + 7200), auto.wait(nine + 7200)), (None, 4 * 3600));
        assert_eq!(auto.due(three), Some(three));
        assert!(!auto.first_today(three), "15:00 keeps the morning's session");
        auto.done(three);
        // After 15:00 the next is 09:00 tomorrow.
        assert_eq!(auto.wait(three + 60), (at(three + 86400, 540) - three - 60) as u64);
        // Asleep for two days, awake at 08:00: nothing is caught up, and
        // the next is that day's 09:00.
        let later = at(three + 3 * 86400, 480);
        assert_eq!((auto.due(later), auto.wait(later)), (None, 3600));
        assert!(auto.badge().contains("09:00 15:00"));
        auto.times.clear();
        assert_eq!(auto.badge(), "");
    }

    #[test]
    fn a_day_line_gives_the_weekend_its_own_times() {
        let mut sat = at(now(), 720);
        while weekday(sat) != 6 {
            sat += 86400;
        }
        let (fri, sun, mon) = (sat - 86400, sat + 86400, sat + 2 * 86400);
        let mut auto = Auto { file: PathBuf::from("/nowhere/auto"), times: Vec::new(), week: Default::default(), last: at(fri, 1290), next: 0 };
        auto.parse("09:00 15:00 21:00\nsat Sunday: 15:00\n");
        assert_eq!(auto.times, [540, 900, 1260]);
        assert_eq!(auto.list(), "09:00 15:00 21:00, Sat Sun 15:00");
        auto.plan();
        // After Friday 21:30, Saturday 09:00 is skipped and 15:00 is next.
        assert_eq!(auto.due(at(sat, 600)), None);
        assert_eq!(auto.next, at(sat, 900));
        assert_eq!(auto.due(at(sat, 905)), Some(at(sat, 900)));
        auto.done(at(sat, 905));
        assert_eq!(auto.next, at(sun, 900));
        auto.done(at(sun, 905));
        assert_eq!(auto.next, at(mon, 540));
        // A day line alone keeps the schedule on; "Sun" with no times leaves Sunday out.
        auto.parse("Sat 12:00\nSun");
        assert!(auto.on() && auto.times.is_empty());
        assert_eq!(auto.list(), "Sat 12:00, Sun none");
    }

    const TODO: &str = "\tInbox\n\tHome\n\t\tPaint\n\t\t[O] Bike\n\t\t\tChain\n\t\t[x] Milk\n\tWork\n\t\t[-] Ask\n";

    #[test]
    fn a_view_key_is_ctrl_digit_anywhere_or_a_bare_digit_in_a_box() {
        assert_eq!(view_key("C-3", false).as_deref(), Some("3"));
        assert_eq!(view_key("C-0", true).as_deref(), Some("0"));
        assert_eq!(view_key("3", true).as_deref(), Some("3"));
        assert_eq!(view_key("3", false), None);
        assert_eq!(view_key("M-3", true), None);
        assert_eq!(view_key("C-S", true), None);
        assert_eq!(view_key("x", true), None);
    }

    #[test]
    fn a_task_goes_to_claude_once_and_copies_moved_left() {
        let lines: Vec<String> = TODO.lines().map(String::from).collect();
        // Line 4 is "\t\t[O] Bike" with "\t\t\tChain" under it.
        assert_eq!(task_item(&lines, 4), "todo:4 [O] Bike\n\t\t\tChain\n");
        assert_eq!(task_copy(&lines, 4), "[O] Bike\n\tChain");
        assert_eq!(task_item(&lines, 99), "");
    }

    #[test]
    fn a_tag_stays_with_its_line_and_goes_to_claude_once() {
        let rows = |ls: &[&str]| ls.iter().enumerate().map(|(i, l)| (Some((i as i64 + 1, line_key(l))), l.to_string())).collect::<Vec<_>>();
        let mut f = Frame::new("");
        f.place(1, 1, 40, 10);
        f.set_rows(rows(&["a", "b", "c"]));
        f.step(1);
        f.tag();
        f.tag();
        // A line comes in above b and c, so their tags go, not to a and b.
        f.set_rows(rows(&["new", "a", "b", "c"]));
        assert!(f.tags.is_empty());
        f.set_rows(rows(&["a", "b", "c"]));
        f.sel = 0;
        f.tag();
        f.step(1);
        f.tag();
        // Tab reads the tags and leaves them; Esc takes them.
        assert_eq!(f.tagged(), vec![(1, line_key("a")), (3, line_key("c"))]);
        assert_eq!(f.tags.len(), 2);
        assert_eq!(f.take_tags(), vec![(1, line_key("a")), (3, line_key("c"))]);
        assert!(f.take_tags().is_empty());
    }

    #[test]
    fn a_tagged_row_gets_the_dot_in_an_empty_first_cell() {
        assert_eq!(tag_dot(" 1  09:00 Meet".into(), true), "•1  09:00 Meet");
        assert_eq!(tag_dot(" 1  09:00 Meet".into(), false), " 1  09:00 Meet");
        assert_eq!(tag_dot("x task".into(), true), "x task");
    }

    #[test]
    fn up_and_down_go_round_past_the_ends() {
        let mut f = Frame::new("");
        f.place(1, 1, 40, 4);
        let mut rows: Vec<(Option<(i64, i64)>, String)> = (1..=5).map(|i| (Some((i, 0)), i.to_string())).collect();
        rows.insert(0, (None, "rule".into()));
        f.set_rows(rows);
        assert_eq!(f.sel, 1);
        f.turn(-1);
        assert_eq!((f.sel, f.top), (5, 4));
        f.turn(1);
        assert_eq!((f.sel, f.top), (1, 1));
        // Marking steps on but stops at the last message.
        f.sel = 5;
        f.step(1);
        assert_eq!(f.sel, 5);
    }

    #[test]
    fn a_shaded_card_is_shaded_to_its_right_edge() {
        let line = style::styled(&pad(" Buy milk", 12), Some(252), Some(234), "");
        assert_eq!(line, "\x1b[38;5;252;48;5;234m Buy milk   \x1b[0m");
        assert_eq!(crust::strip_ansi(&pad(" A long task name", 8)).chars().count(), 8);
    }

    #[test]
    fn the_picked_row_keeps_its_colours_on_grey() {
        let mut f = Frame::new("");
        f.place(0, 0, 30, 5);
        f.rows = vec![(Some((1, 1)), style::fg("[2026-12-20]", 46) + " Move")];
        let row = &f.lines(true)[0];
        assert!(row.contains(&style::set_bg(238)), "{row:?}");
        assert!(row.contains(&style::set_fg(46)), "{row:?}");
        assert_eq!(crust::strip_ansi(row).trim_end(), "[2026-12-20] Move");
        // Unfocused, the row is drawn as it came.
        assert_eq!(f.lines(false)[0], f.rows[0].1);
    }

    #[test]
    fn lanes_are_the_top_lines_and_cards_the_lines_under_them() {
        let lanes = lanes_of(TODO);
        let names: Vec<&str> = lanes.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, ["Inbox", "Home", "Work"]);
        let home: Vec<(&str, usize)> = lanes[1].cards.iter().map(|c| (c.text.as_str(), c.col)).collect();
        assert_eq!(home, [("Paint", 0), ("Bike", 1), ("Milk", 3)]);
        assert_eq!((lanes[2].cards[0].text.as_str(), lanes[2].cards[0].col), ("Ask", 2));
    }

    #[test]
    fn a_task_parked_on_a_meeting_is_found_under_waiting_alone() {
        let todo = "Work\n\t[? Bob @ Standup] Not parked\nWaiting\n\t[? alice@example.com] Send the price (since 2026-12-03)\n\
                    \t[? Bob @ Weekly Sync] Ask about the cards (since 2026-12-03)\n\n\t[x] [? Bob @ Standup] Done\nHome\n\tPaint";
        assert_eq!(parked(todo), [("weekly sync".to_string(), "Bob: Ask about the cards".to_string())]);
    }

    #[test]
    fn a_column_is_the_box_in_front() {
        assert_eq!(in_column("\t\tPaint", 1), "\t\t[O] Paint");
        assert_eq!(in_column("\t\t[O] Bike", 3), "\t\t[x] Bike");
        assert_eq!(in_column("\t\t[x] Milk", 0), "\t\tMilk");
    }

    #[test]
    fn a_task_moves_to_another_lane_with_what_is_under_it() {
        let mut lines: Vec<String> = TODO.lines().map(String::from).collect();
        to_lane(&mut lines, 3, 0);
        assert_eq!(lines, ["\tInbox", "\t\t[O] Bike", "\t\t\tChain", "\tHome", "\t\tPaint", "\t\t[x] Milk", "\tWork", "\t\t[-] Ask"]);
        to_lane(&mut lines, 1, 6);
        assert_eq!(lines[3..], ["\t\t[x] Milk", "\tWork", "\t\t[-] Ask", "\t\t[O] Bike", "\t\t\tChain"]);
    }

    #[test]
    fn a_long_task_wraps_at_spaces_and_ends_in_dots() {
        assert_eq!(wrap("one two three four", 9, 3), ["one two", "three", "four"]);
        assert_eq!(wrap("one two three four", 9, 2), ["one two", "three …"]);
    }
}
