//! The ways to send the screen, `--mode` or the menu that asks for it: 720p for games on a weak
//! network, 900p for games on a good one, 1080p for videos and light games. A mode is only the
//! largest picture sent: the capture scales a larger screen down to it, and never scales one up
//! (`vaapi_encoder::scale`).
//!
//! A heavy game in 1080p at 30 fps made P-frames of ~20 KB with the QP already at 41, ~5 Mbit/s
//! (Deadlock, 2026-12-27): with less than that the encoder skips frames. 720p has 44% of the
//! pixels, 900p 69%.

use std::io::{self, BufRead, Write};
use vaapi_encoder::scale::{self, Bounds};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// 720p, for games on a weak network
    Game,
    /// 900p, for games on a good network
    Balanced,
    /// 1080p, for videos and light games
    Watch,
}

const MENU: &str = "\
What will you share?
  1) game      720p, for games on a weak network: fewer pixels, so the motion stays smooth
  2) watch     1080p, for videos and light games: the sharpest picture
  3) balanced  900p, recommended for games on a good network: sharper than 720p
";
const QUESTION: &str = "Mode [1, 2 or 3]: ";

#[cfg_attr(not(feature = "screen"), allow(dead_code))]
impl Mode {
    /// The value of `--mode`, and the panel's.
    pub fn from_option(text: &str) -> Option<Self> {
        match text {
            "game" => Some(Self::Game),
            "balanced" => Some(Self::Balanced),
            "watch" => Some(Self::Watch),
            _ => None,
        }
    }

    pub fn option(self) -> &'static str {
        match self {
            Self::Game => "game",
            Self::Balanced => "balanced",
            Self::Watch => "watch",
        }
    }

    /// An answer to the menu: the number or the name.
    fn from_answer(line: &str) -> Option<Self> {
        match line.trim().to_ascii_lowercase().as_str() {
            "1" => Some(Self::Game),
            "2" => Some(Self::Watch),
            "3" => Some(Self::Balanced),
            name => Self::from_option(name),
        }
    }

    /// The largest picture sent.
    pub fn bounds(self) -> Bounds {
        match self {
            Self::Game => scale::HD,
            Self::Balanced => scale::HD_PLUS,
            Self::Watch => scale::FULL_HD,
        }
    }

    /// `game (720p)`, for the terminal.
    pub fn describe(self) -> &'static str {
        match self {
            Self::Game => "game (720p)",
            Self::Balanced => "balanced (900p)",
            Self::Watch => "watch (1080p)",
        }
    }
}

/// The mode without `--mode`: asked on a terminal, until the answer is one of them; 1080p,
/// saying so, when there is nobody to ask (`terminal` false, or the input ended).
///
/// The question ends without a new line, and the output may be a pipe (`tee`): it is flushed
/// before waiting for the answer. An output that is gone does not stop the choice.
pub fn choose(terminal: bool, input: &mut impl BufRead, output: &mut impl Write) -> Mode {
    let mut say = |text: &str| {
        let _ = output
            .write_all(text.as_bytes())
            .and_then(|()| output.flush());
    };
    if !terminal {
        say("mode: watch (1080p): no terminal to ask on; choose with --mode game|balanced|watch\n");
        return Mode::Watch;
    }
    say(MENU);
    loop {
        say(QUESTION);
        let mut line = Vec::new();
        // Bytes, not a String: a stray one that is not UTF-8 is a wrong answer, not an error
        match input.read_until(b'\n', &mut line) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Ok(n) if n > 0 => {}
            Ok(_) | Err(_) => {
                say("\nmode: watch (1080p): no answer; choose with --mode game|balanced|watch\n");
                return Mode::Watch;
            }
        }
        if let Some(mode) = Mode::from_answer(&String::from_utf8_lossy(&line)) {
            return mode;
        }
        say("Please answer 1, 2 or 3.\n");
    }
}

/// [`choose`] on this process's input and output, on a thread of its own: a read of the terminal
/// cannot be cancelled, and Ctrl+C has to stop the program while it waits (the thread ends with
/// the process, which a tokio blocking task would hold up).
#[cfg_attr(not(feature = "screen"), allow(dead_code))]
pub async fn ask() -> Result<Mode, String> {
    let (answer, chosen) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("mode-menu".to_owned())
        .spawn(move || {
            let stdin = io::stdin();
            let terminal = io::IsTerminal::is_terminal(&stdin);
            let _ = answer.send(choose(terminal, &mut stdin.lock(), &mut io::stdout()));
        })
        .map_err(|e| format!("asking for the mode: {e}"))?;
    chosen
        .await
        .map_err(|_| "asking for the mode failed: use --mode game|balanced|watch".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Everything written, and how much of it had been flushed.
    #[derive(Default)]
    struct Output {
        text: Vec<u8>,
        flushed: usize,
    }

    #[derive(Default)]
    struct Screen(RefCell<Output>);

    impl Write for &Screen {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().text.extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            let mut o = self.0.borrow_mut();
            o.flushed = o.text.len();
            Ok(())
        }
    }

    /// Answers one line at a time, checking at each that the question is already out.
    struct Person<'a> {
        lines: Vec<&'static [u8]>,
        sees: &'a Screen,
        now: &'static [u8],
    }

    impl io::Read for Person<'_> {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            unreachable!("read by lines")
        }
    }

    impl BufRead for Person<'_> {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            if self.now.is_empty() {
                let o = self.sees.0.borrow();
                assert_eq!(o.flushed, o.text.len(), "all flushed before waiting");
                assert!(
                    o.text.ends_with(QUESTION.as_bytes()),
                    "asked before waiting"
                );
                if !self.lines.is_empty() {
                    self.now = self.lines.remove(0);
                }
            }
            Ok(self.now)
        }

        fn consume(&mut self, n: usize) {
            self.now = &self.now[n..];
        }
    }

    fn answers(lines: &[&'static [u8]]) -> (Mode, String) {
        let output = Screen::default();
        let mut person = Person {
            lines: lines.to_vec(),
            sees: &output,
            now: b"",
        };
        let mode = choose(true, &mut person, &mut &output);
        let text = String::from_utf8(output.0.into_inner().text).unwrap();
        (mode, text)
    }

    #[test]
    fn test_the_menu_takes_a_number_or_a_name() {
        for (line, mode) in [
            (&b"1\n"[..], Mode::Game),
            (b"2\n", Mode::Watch),
            (b" Game \r\n", Mode::Game),
            (b"WATCH\n", Mode::Watch),
            (b"3\n", Mode::Balanced),
            (b"Balanced\n", Mode::Balanced),
            (b"1", Mode::Game),
        ] {
            let (chosen, text) = answers(&[line]);
            assert_eq!(chosen, mode, "{line:?}");
            assert_eq!(text, format!("{MENU}{QUESTION}"));
        }
        for says in [
            "1) game      720p, for games on a weak network",
            "2) watch     1080p, for videos",
            "3) balanced  900p, recommended for games on a good network",
        ] {
            assert!(MENU.contains(says), "{says}");
        }
    }

    #[test]
    fn test_a_wrong_answer_is_asked_again() {
        let (mode, text) = answers(&[b"\n", b"4\n", b"12\n", b"\xff\n", b"1\n"]);
        assert_eq!(mode, Mode::Game);
        assert_eq!(text.matches(QUESTION).count(), 5);
        assert_eq!(text.matches("Please answer 1, 2 or 3.").count(), 4);
        assert_eq!(text.matches(MENU).count(), 1, "the menu once");
    }

    #[test]
    fn test_with_nobody_to_ask_it_is_1080p_and_says_so() {
        // The input is not even read
        let mut output = Vec::new();
        let mode = choose(false, &mut &b"1\n"[..], &mut output);
        assert_eq!(mode, Mode::Watch);
        let text = String::from_utf8(output).unwrap();
        assert!(
            text.contains("1080p") && text.contains("--mode game|balanced|watch"),
            "{text}"
        );
        assert!(!text.contains(QUESTION));
        // Ctrl+D at the question
        let (mode, text) = answers(&[]);
        assert_eq!(mode, Mode::Watch);
        assert!(text.contains("no answer"), "{text}");
    }

    #[test]
    fn test_what_each_mode_sends_of_a_1080p_screen() {
        assert_eq!(Mode::Game.bounds().fit(1920, 1080), (1280, 720));
        assert_eq!(Mode::Balanced.bounds().fit(1920, 1080), (1600, 900));
        assert_eq!(Mode::Watch.bounds().fit(1920, 1080), (1920, 1080));
    }
}
