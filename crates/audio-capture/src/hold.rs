//! Holds the captured sound for a moment before letting it out.
//!
//! A program can stop being allowed while it is captured: it says its name late, or opens the
//! microphone. That news and its sound come by different ways, and the sound may come first. So
//! each block waits [`HOLD`], and then for PipeWire to answer that it has no news left from
//! before. If the news is bad, everything held is thrown away: the block is a mix, and one
//! program cannot be taken out of it.
//!
//! Pure: `capture` brings the blocks, the clock and PipeWire's answers.

use std::{collections::VecDeque, time::Duration};

pub const RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;

/// How long a block waits before PipeWire is asked about it. The news of a program behind
/// PipeWire's PulseAudio server takes two hops.
pub const HOLD: Duration = Duration::from_millis(20);

/// After the links are gone, how much longer what comes is thrown away: a graph cycle and the
/// resampler still have some of the old sound.
const TAIL: Duration = Duration::from_millis(50);

/// How long before links that did not go are told to go again.
const REMOVE_AGAIN: Duration = Duration::from_millis(100);

/// A block waiting longer than this is thrown away: PipeWire stopped answering.
const MAX_WAIT: Duration = Duration::from_secs(1);

/// Captured sound: [`CHANNELS`] interleaved, at [`RATE`].
#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    /// When its first sample was captured, on CLOCK_MONOTONIC. Blocks need not be contiguous:
    /// there is none while no program is captured
    pub at: Duration,
    pub samples: Vec<f32>,
}

#[derive(Debug, Default)]
pub struct Hold {
    held: VecDeque<(u64, Duration, Block)>,
    /// Blocks so far: each one's number
    count: u64,
    /// The newest block PipeWire was asked about
    asked: u64,
    /// The last [`Hold::taint`] whose links are still there
    tainted: Option<u64>,
    taints: u64,
    /// Its links did not go: when to remove them again
    remove_again: Option<Duration>,
    /// Blocks from before this are thrown away
    clean_from: Duration,
}

impl Hold {
    pub fn push(&mut self, block: Block, now: Duration) {
        if self.tainted.is_none() && block.at >= self.clean_from {
            self.count += 1;
            self.held.push_back((self.count, now, block));
        }
    }

    /// The newest block to ask PipeWire about now, if there is one not asked about yet. Its
    /// answer goes to [`Hold::confirmed`].
    pub fn to_ask(&mut self, now: Duration) -> Option<u64> {
        while self
            .held
            .front()
            .is_some_and(|(_, came, _)| now.saturating_sub(*came) > MAX_WAIT)
        {
            self.held.pop_front();
        }
        let (number, ..) = self
            .held
            .iter()
            .rev()
            .find(|(_, came, _)| now.saturating_sub(*came) >= HOLD)?;
        (*number > self.asked).then(|| {
            self.asked = *number;
            *number
        })
    }

    /// PipeWire had no bad news up to the block `number`: those still held can go.
    pub fn confirmed(&mut self, number: u64) -> Vec<Block> {
        let ready = self.held.partition_point(|(n, ..)| *n <= number);
        self.held.drain(..ready).map(|(.., block)| block).collect()
    }

    /// Something that may not be captured is, or was a moment ago: throws away what is held and
    /// what comes, until the links are gone ([`Hold::removal_answered`] with this number).
    pub fn taint(&mut self) -> u64 {
        self.held.clear();
        self.taints += 1;
        self.tainted = Some(self.taints);
        self.remove_again = None;
        self.taints
    }

    /// PipeWire answered that it did all it was asked for the taint `number`. That is not that it
    /// could: a removal can be refused. Only `gone`, that the graph shows no link left that should
    /// not be there, lets sound out again.
    pub fn removal_answered(&mut self, number: u64, gone: bool, now: Duration) {
        if self.tainted != Some(number) {
            return;
        }
        if gone {
            self.tainted = None;
            self.clean_from = now + TAIL;
        } else {
            self.remove_again = Some(now + REMOVE_AGAIN);
        }
    }

    /// The taint whose links must be told to go again now, if there is one. The answer goes to
    /// [`Hold::removal_answered`].
    pub fn to_remove_again(&mut self, now: Duration) -> Option<u64> {
        self.remove_again.take_if(|at| now >= *at)?;
        self.tainted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    fn block(at: u64) -> Block {
        Block {
            at: ms(at),
            samples: vec![0.5; 4],
        }
    }

    #[test]
    fn test_a_block_goes_only_after_the_wait_and_the_answer() {
        let mut hold = Hold::default();
        hold.push(block(100), ms(100));
        assert_eq!(hold.to_ask(ms(119)), None);
        assert_eq!(hold.to_ask(ms(120)), Some(1));
        assert_eq!(hold.to_ask(ms(121)), None, "asked already");
        // Came after the question: the answer says nothing of it
        hold.push(block(121), ms(121));
        assert_eq!(hold.confirmed(1), [block(100)]);
        assert_eq!(hold.confirmed(1), []);
        assert_eq!(hold.to_ask(ms(141)), Some(2));
        assert_eq!(hold.confirmed(2), [block(121)]);
    }

    #[test]
    fn test_bad_news_throws_away_what_is_held_and_what_comes() {
        let mut hold = Hold::default();
        hold.push(block(100), ms(100));
        assert_eq!(hold.to_ask(ms(120)), Some(1));
        let taint = hold.taint();
        assert_eq!(hold.confirmed(1), [], "the answer came too late");
        hold.push(block(130), ms(130));
        hold.removal_answered(taint, true, ms(140));
        // Still from the graph's last cycles
        hold.push(block(189), ms(189));
        assert_eq!(hold.to_ask(ms(500)), None);
        hold.push(block(190), ms(190));
        let asked = hold.to_ask(ms(210)).unwrap();
        assert_eq!(hold.confirmed(asked), [block(190)]);
    }

    #[test]
    fn test_a_second_taint_waits_for_its_own_links() {
        let mut hold = Hold::default();
        let first = hold.taint();
        let second = hold.taint();
        hold.removal_answered(first, true, ms(100));
        hold.push(block(500), ms(500));
        assert_eq!(hold.to_ask(ms(600)), None);
        hold.removal_answered(second, true, ms(600));
        hold.push(block(700), ms(700));
        assert!(hold.to_ask(ms(800)).is_some());
    }

    #[test]
    fn test_nothing_goes_out_while_a_link_that_should_go_is_still_there() {
        let mut hold = Hold::default();
        let taint = hold.taint();
        assert_eq!(hold.to_remove_again(ms(100)), None, "not answered yet");
        // Refused three times: each one is tried again, a while later
        for round in 1..=3 {
            let now = round * 1000;
            hold.removal_answered(taint, false, ms(now));
            assert_eq!(hold.to_remove_again(ms(now + 99)), None);
            hold.push(block(now + 99), ms(now + 99));
            assert_eq!(hold.to_ask(ms(now + 200)), None, "let out");
            assert_eq!(hold.to_remove_again(ms(now + 200)), Some(taint));
            assert_eq!(hold.to_remove_again(ms(now + 201)), None, "asked already");
        }
        hold.removal_answered(taint, true, ms(4000));
        hold.push(block(4049), ms(4049));
        assert_eq!(hold.to_ask(ms(4100)), None, "the graph's last cycles");
        hold.push(block(4100), ms(4100));
        assert!(hold.to_ask(ms(4200)).is_some());
    }

    #[test]
    fn test_a_new_taint_takes_over_a_removal_that_failed() {
        let mut hold = Hold::default();
        let first = hold.taint();
        hold.removal_answered(first, false, ms(0));
        let second = hold.taint();
        assert_eq!(
            hold.to_remove_again(ms(500)),
            None,
            "the second's is on its way"
        );
        hold.removal_answered(second, false, ms(500));
        assert_eq!(hold.to_remove_again(ms(600)), Some(second));
    }

    #[test]
    fn test_nothing_waits_forever_for_an_answer() {
        let mut hold = Hold::default();
        hold.push(block(0), ms(0));
        assert_eq!(hold.to_ask(ms(20)), Some(1));
        assert_eq!(hold.to_ask(ms(1100)), None);
        assert_eq!(hold.confirmed(1), []);
    }
}
