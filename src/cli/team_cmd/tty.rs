//! The terminal side of the team verbs: the tty check, a line read with echo
//! off, and the recovery phrase screen shared by `recovery new` and
//! `recovery use`. A secret is only ever read here, never from argv, the
//! environment or a pipe; a pty (for example `script`) counts as a tty.

use std::io::{BufRead, IsTerminal, Write};

use anyhow::{bail, Result};

use super::refuse;
use crate::team::words::cant;

/// Both ends are a terminal: only then may a phrase be shown or read.
pub fn is_tty() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// Echo and signal keys off on stdin until dropped. With ISIG off Ctrl-C
/// arrives as a plain byte (the readers turn it into a cancel), so no signal
/// can leave the terminal without echo or inside the alternate screen.
struct Quiet {
    old: libc::termios,
}

impl Quiet {
    fn on() -> Result<Self> {
        // SAFETY: plain termios calls on stdin; `old` is fully written by a
        // successful tcgetattr.
        unsafe {
            let mut old: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut old) != 0 {
                bail!("stdin is not a terminal");
            }
            let mut quiet = old;
            quiet.c_lflag &= !(libc::ECHO | libc::ISIG);
            if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &quiet) != 0 {
                bail!("cannot turn terminal echo off");
            }
            Ok(Self { old })
        }
    }
}

impl Drop for Quiet {
    fn drop(&mut self) {
        // SAFETY: puts back the attributes read in `on`.
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.old);
        }
    }
}

/// The alternate screen, left again on drop (also on an error return).
struct AltScreen;

impl AltScreen {
    fn enter() -> Result<Self> {
        let mut out = std::io::stdout();
        // 2J and H clear what the alternate buffer may still hold.
        write!(out, "\x1b[?1049h\x1b[2J\x1b[H")?;
        out.flush()?;
        Ok(Self)
    }
}

impl Drop for AltScreen {
    fn drop(&mut self) {
        let mut out = std::io::stdout();
        let _ = write!(out, "\x1b[?1049l");
        let _ = out.flush();
    }
}

/// One line from stdin without its newline; a Ctrl-C byte or end of input
/// cancels.
fn read_raw_line() -> Result<String> {
    let mut line = String::new();
    let n = std::io::stdin().lock().read_line(&mut line)?;
    if n == 0 || line.contains('\u{3}') {
        bail!("cancelled");
    }
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

/// The prompt goes to stderr so `--json` output on stdout stays clean.
fn prompt_to_stderr(prompt: &str) {
    let mut err = std::io::stderr();
    let _ = write!(err, "{prompt} ");
    let _ = err.flush();
}

pub fn read_line(prompt: &str) -> Result<String> {
    prompt_to_stderr(prompt);
    read_raw_line()
}

/// A secret line (the recovery phrase): echo is off while it is typed.
pub fn read_line_noecho(prompt: &str) -> Result<String> {
    prompt_to_stderr(prompt);
    let line = {
        let _quiet = Quiet::on()?;
        read_raw_line()
    };
    eprintln!();
    line
}

/// Tries per read-back word before the phrase is refused.
const TRIES: usize = 3;

/// The screen text, one string per line (pure, so a test can check the order).
pub(crate) fn screen_lines(phrase: &[String]) -> Vec<String> {
    vec![
        "Recovery phrase (shown once, write it down):".to_string(),
        String::new(),
        phrase.join(" "),
        String::new(),
        "sshub asks for this phrase only in sshub team recovery use; nobody else needs it."
            .to_string(),
        String::new(),
        "Press Enter to continue".to_string(),
    ]
}

/// The 1-based positions to ask back, ascending, from the 0-based pair of
/// `recovery::read_back_words`.
pub(crate) fn ask_positions(raw: [usize; 2]) -> [usize; 2] {
    let (a, b) = (raw[0].min(raw[1]), raw[0].max(raw[1]));
    [a + 1, b + 1]
}

/// Does `typed` match word `n` (1-based) of the phrase?
pub(crate) fn word_matches(phrase: &[String], n: usize, typed: &str) -> bool {
    phrase
        .get(n - 1)
        .is_some_and(|w| w.eq_ignore_ascii_case(typed.trim()))
}

pub(crate) fn mismatch_refusal() -> String {
    cant(
        "save a recovery phrase",
        "the words did not match",
        &["Nothing was saved."],
    )
}

/// Show `phrase` on the alternate screen, wait for Enter, then ask two words
/// back. Returns Ok only when both were typed right; otherwise the refusal
/// (the caller has saved nothing yet).
pub fn phrase_screen(phrase: &[String]) -> Result<()> {
    if !is_tty() {
        return Err(refuse(cant(
            "save a recovery phrase",
            "it is shown only on a terminal",
            &["Run it in a terminal."],
        )));
    }
    let asks = ask_positions(crate::team::recovery::read_back_words(phrase));
    let _quiet = Quiet::on()?;
    let ok = {
        let _alt = AltScreen::enter()?;
        let mut out = std::io::stdout();
        for l in screen_lines(phrase) {
            writeln!(out, "{l}")?;
        }
        out.flush()?;
        read_raw_line()?;
        let mut all = true;
        'words: for n in asks {
            for _ in 0..TRIES {
                write!(out, "Type word {n}: ")?;
                out.flush()?;
                let typed = read_raw_line()?;
                writeln!(out)?;
                if word_matches(phrase, n, &typed) {
                    continue 'words;
                }
            }
            all = false;
            break;
        }
        all
    };
    if ok {
        Ok(())
    } else {
        Err(refuse(mismatch_refusal()))
    }
}
