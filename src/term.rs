//! Small terminal toolkit: raw-mode guard, line output and an inline
//! arrow-key menu. Output stays in the normal screen so scrollback works.

use std::io::{self, Write};
use std::time::Duration;

use anyhow::Result;
use crossterm::cursor::{Hide, MoveToColumn, MoveUp, Show};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::style::{Color, Stylize};
use crossterm::terminal::{self, Clear, ClearType};
use crossterm::{execute, queue};

pub const ACCENT: Color = Color::Rgb {
    r: 0xc0,
    g: 0x84,
    b: 0xfc,
};
pub const ACCENT2: Color = Color::Rgb {
    r: 0x5e,
    g: 0xea,
    b: 0xd4,
};
pub const DIM: Color = Color::DarkGrey;
pub const OK: Color = Color::Rgb {
    r: 0x4a,
    g: 0xde,
    b: 0x80,
};
pub const WARN: Color = Color::Rgb {
    r: 0xfa,
    g: 0xcc,
    b: 0x15,
};
pub const BAD: Color = Color::Rgb {
    r: 0xf8,
    g: 0x71,
    b: 0x71,
};

/// Keeps the terminal in raw mode for its lifetime, restoring it on drop
/// and on panic.
pub struct RawGuard;

impl RawGuard {
    pub fn new() -> Result<Self> {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore();
            prev(info);
        }));
        terminal::enable_raw_mode()?;
        execute!(io::stdout(), Hide)?;
        Ok(RawGuard)
    }
}

impl Drop for RawGuard {
    fn drop(&mut self) {
        restore();
    }
}

fn restore() {
    let _ = execute!(io::stdout(), Show);
    let _ = terminal::disable_raw_mode();
}

/// Run `f` with a normal (cooked) terminal, e.g. for a child process.
pub fn cooked<T>(f: impl FnOnce() -> T) -> T {
    let _ = execute!(
        io::stdout(),
        MoveToColumn(0),
        Clear(ClearType::CurrentLine),
        Show
    );
    let _ = terminal::disable_raw_mode();
    let r = f();
    let _ = terminal::enable_raw_mode();
    let _ = execute!(io::stdout(), Hide);
    r
}

pub fn width() -> usize {
    match terminal::size() {
        Ok((w, _)) if w > 0 => (w as usize).max(20),
        _ => 80,
    }
}

/// Print a line in raw mode (raw mode needs an explicit `\r`).
pub fn line(s: impl std::fmt::Display) {
    let mut out = io::stdout();
    let _ = queue!(out, MoveToColumn(0), Clear(ClearType::CurrentLine));
    let _ = write!(out, "{s}\r\n");
    let _ = out.flush();
}

/// Next key press within `timeout`, if any. Resize and release events are
/// swallowed.
pub fn key(timeout: Duration) -> Result<Option<KeyEvent>> {
    if event::poll(timeout)?
        && let Event::Key(k) = event::read()?
        && k.kind != KeyEventKind::Release
    {
        return Ok(Some(k));
    }
    Ok(None)
}

pub fn is_ctrl_c(k: &KeyEvent) -> bool {
    k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c')
}

/// The key as a shortcut: letters match in either case, so shortcuts still
/// work with Caps Lock on.
pub fn shortcut(k: &KeyEvent) -> KeyCode {
    match k.code {
        KeyCode::Char(c) => KeyCode::Char(c.to_ascii_lowercase()),
        code => code,
    }
}

/// Truncate to `max` characters, adding an ellipsis.
pub fn fit(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else if max == 0 {
        String::new()
    } else {
        let mut t: String = s.chars().take(max - 1).collect();
        t.push('…');
        t
    }
}

pub struct Item {
    pub label: String,
    pub hint: String,
    pub color: Color,
}

impl Item {
    pub fn new(label: impl Into<String>, hint: impl Into<String>, color: Color) -> Self {
        Self {
            label: label.into(),
            hint: hint.into(),
            color,
        }
    }
}

pub enum Pick {
    Index(usize),
    /// One of the extra hotkeys was pressed.
    Key(char),
    Cancel,
}

/// Inline menu. Arrows/j/k move, Enter or a digit picks, Esc/q cancels,
/// and any char in `hotkeys` returns `Pick::Key`. The menu collapses to a
/// one-line summary when done.
pub fn select(
    title: &str,
    items: &[Item],
    start: usize,
    hotkeys: &str,
    footer: &str,
) -> Result<Pick> {
    let mut sel = start.min(items.len().saturating_sub(1));
    let mut out = io::stdout();
    let label_w = items
        .iter()
        .map(|i| i.label.chars().count())
        .max()
        .unwrap_or(0);
    let lines = items.len() + 2;
    let mut drawn = false;

    let pick = loop {
        if drawn {
            queue!(
                out,
                MoveToColumn(0),
                MoveUp(lines as u16 - 1),
                Clear(ClearType::FromCursorDown)
            )?;
        }
        let w = width();
        write!(out, "{} {}\r\n", "?".with(ACCENT).bold(), title.bold())?;
        for (i, it) in items.iter().enumerate() {
            let num = if i < 9 {
                format!("{}", i + 1)
            } else {
                " ".into()
            };
            let label = format!("{:<label_w$}", it.label);
            let hint = fit(&it.hint, w.saturating_sub(label_w + 9));
            if i == sel {
                write!(
                    out,
                    "{} {} {}  {}\r\n",
                    " ❯".with(ACCENT).bold(),
                    num.with(DIM),
                    label.with(it.color).bold().underlined(),
                    hint.with(DIM)
                )?;
            } else {
                write!(
                    out,
                    "   {} {}  {}\r\n",
                    num.with(DIM),
                    label.with(it.color),
                    hint.with(DIM)
                )?;
            }
        }
        // Memory first, then as much of the key hints as fits.
        let mut room = w - 1;
        for (i, (s, c)) in crate::mem::segments().iter().enumerate() {
            let sep = if i == 0 { "  " } else { " · " };
            let n = sep.chars().count() + s.chars().count();
            if n > room {
                break;
            }
            room -= n;
            write!(out, "{}{}", sep.with(DIM), s.clone().with(*c))?;
        }
        let footer = if room < w - 1 {
            format!("  {}", footer.trim_start())
        } else {
            footer.to_string()
        };
        write!(out, "{}", fit(&footer, room).with(DIM))?;
        out.flush()?;
        drawn = true;

        let Some(k) = key(Duration::from_secs(1))? else {
            continue;
        };
        match shortcut(&k) {
            _ if is_ctrl_c(&k) => break Pick::Cancel,
            KeyCode::Up | KeyCode::Char('k') => sel = (sel + items.len() - 1) % items.len(),
            KeyCode::Down | KeyCode::Char('j') => sel = (sel + 1) % items.len(),
            KeyCode::Home => sel = 0,
            KeyCode::End => sel = items.len() - 1,
            KeyCode::Enter => break Pick::Index(sel),
            KeyCode::Esc | KeyCode::Char('q') => break Pick::Cancel,
            KeyCode::Char(c) if c.is_ascii_digit() => {
                let n = c.to_digit(10).unwrap() as usize;
                if (1..=items.len()).contains(&n) {
                    sel = n - 1;
                    break Pick::Index(sel);
                }
            }
            KeyCode::Char(c) if hotkeys.contains(c) => break Pick::Key(c),
            _ => {}
        }
    };

    // Collapse to a summary line.
    queue!(
        out,
        MoveToColumn(0),
        MoveUp(lines as u16 - 1),
        Clear(ClearType::FromCursorDown)
    )?;
    if let Pick::Index(i) = &pick {
        write!(
            out,
            "{} {} {}\r\n",
            "✔".with(OK),
            title.with(DIM),
            items[*i].label.clone().with(ACCENT2)
        )?;
    }
    out.flush()?;
    Ok(pick)
}

/// Completes the text before the cursor: the new text, and the candidates
/// to list if there are several.
pub type Complete<'a> = &'a mut dyn FnMut(&str) -> (String, Vec<String>);

/// One-line text input. Enter hands the text to `accept`, whose error is
/// shown while the prompt stays open. Returns false if cancelled. Like the
/// menu, it collapses to a one-line summary when done.
pub fn prompt(
    title: &str,
    start: &str,
    footer: &str,
    complete: Complete,
    accept: &mut dyn FnMut(&str) -> Result<(), String>,
) -> Result<bool> {
    let mut out = io::stdout();
    let mut text: Vec<char> = start.chars().collect();
    let mut cur = text.len();
    let mut message: Option<(String, Color)> = None;
    let mut drawn = false;

    let accepted = loop {
        if drawn {
            queue!(
                out,
                MoveToColumn(0),
                MoveUp(2),
                Clear(ClearType::FromCursorDown)
            )?;
        }
        let w = width();
        // Keep the cursor, drawn as an inverted cell, in view.
        let room = w - 5;
        let from = (cur + 1).saturating_sub(room);
        let to = text.len().min(from + room);
        let before: String = text[from..cur].iter().collect();
        let at = text.get(cur).copied().unwrap_or(' ');
        let after: String = text[(cur + 1).min(to)..to].iter().collect();
        write!(
            out,
            "{} {}\r\n",
            "?".with(ACCENT).bold(),
            fit(title, w - 3).bold()
        )?;
        write!(
            out,
            " {} {before}{}{after}\r\n",
            "❯".with(ACCENT).bold(),
            at.to_string().reverse()
        )?;
        let (hint, color) = message.take().unwrap_or((footer.to_string(), DIM));
        write!(out, "  {}", fit(&hint, w - 3).with(color))?;
        out.flush()?;
        drawn = true;

        let k = loop {
            if let Some(k) = key(Duration::from_secs(1))? {
                break k;
            }
        };
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            _ if is_ctrl_c(&k) => break false,
            KeyCode::Esc => break false,
            KeyCode::Enter => match accept(&text.iter().collect::<String>()) {
                Ok(()) => break true,
                Err(e) => message = Some((e, BAD)),
            },
            KeyCode::Tab => {
                let head: String = text[..cur].iter().collect();
                let (new, candidates) = complete(&head);
                let new: Vec<char> = new.chars().collect();
                let len = new.len();
                text.splice(..cur, new);
                cur = len;
                if !candidates.is_empty() {
                    message = Some((candidates.join("  "), ACCENT2));
                }
            }
            KeyCode::Left => cur = cur.saturating_sub(1),
            KeyCode::Right => cur = (cur + 1).min(text.len()),
            KeyCode::Home => cur = 0,
            KeyCode::End => cur = text.len(),
            KeyCode::Char('a') if ctrl => cur = 0,
            KeyCode::Char('e') if ctrl => cur = text.len(),
            KeyCode::Char('u') if ctrl => {
                text.drain(..cur);
                cur = 0;
            }
            // Back to the previous `/`.
            KeyCode::Char('w') if ctrl => {
                let mut i = cur.saturating_sub(1);
                while i > 0 && text[i - 1] != '/' {
                    i -= 1;
                }
                text.drain(i..cur);
                cur = i;
            }
            KeyCode::Backspace if cur > 0 => {
                cur -= 1;
                text.remove(cur);
            }
            KeyCode::Delete if cur < text.len() => {
                text.remove(cur);
            }
            KeyCode::Char(c) if !ctrl && !k.modifiers.contains(KeyModifiers::ALT) => {
                text.insert(cur, c);
                cur += 1;
            }
            _ => {}
        }
    };

    queue!(
        out,
        MoveToColumn(0),
        MoveUp(2),
        Clear(ClearType::FromCursorDown)
    )?;
    if accepted {
        write!(
            out,
            "{} {} {}\r\n",
            "✔".with(OK),
            title.with(DIM),
            text.iter().collect::<String>().with(ACCENT2)
        )?;
    }
    out.flush()?;
    Ok(accepted)
}
