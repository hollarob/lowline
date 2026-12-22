//! Replaces a processor in a running lane without a gap: the new one runs along until it has filled
//! up with sound, then the output is crossfaded, and the old one goes back to the control side.

use super::graph::Processor;
use super::util::{Fade, Planar};
use rtrb::{Consumer, Producer, RingBuffer};

type Boxed = Box<dyn Processor>;

/// The callback's side.
pub struct Swap {
    current: Boxed,
    /// The new one, and for how many frames it still only listens.
    next: Option<(Boxed, usize)>,
    incoming: Consumer<(Boxed, usize)>,
    old: Producer<Boxed>,
    other: Planar,
    fade: Fade,
}

/// The control side.
pub struct SwapHandle {
    incoming: Producer<(Boxed, usize)>,
    old: Consumer<Boxed>,
}

impl SwapHandle {
    /// `warm`: how many frames the new processor needs until it sounds as if it had always run.
    /// False if an earlier replacement still waits.
    pub fn replace(&mut self, processor: Boxed, warm: usize) -> bool {
        self.incoming.push((processor, warm)).is_ok()
    }

    /// The processor that was replaced, once nobody uses it any more.
    pub fn take_old(&mut self) -> Option<Boxed> {
        self.old.pop().ok()
    }
}

impl Swap {
    /// For `channels` output channels and blocks of up to `frames`.
    pub fn new(current: Boxed, channels: usize, frames: usize, rate: f64) -> (Self, SwapHandle) {
        let (to_callback, incoming) = RingBuffer::new(1);
        let (old, from_callback) = RingBuffer::new(1);
        let (other, fade) = (Planar::new(channels, frames), Fade::rising(rate));
        let swap = Self { current, next: None, incoming, old, other, fade };
        (swap, SwapHandle { incoming: to_callback, old: from_callback })
    }
}

impl Processor for Swap {
    fn process(&mut self, input: &Planar, output: &mut Planar, frames: usize) -> bool {
        // Only if there is room to give the old one back: it must not be freed here.
        if self.next.is_none() && !self.old.is_full() {
            self.next = self.incoming.pop().ok();
            self.fade.restart();
        }
        let works = self.current.process(input, output, frames);
        let Some((next, warm)) = &mut self.next else { return works };
        let next_works = next.process(input, &mut self.other, frames);
        if *warm > 0 {
            *warm = warm.saturating_sub(frames);
            return works;
        }
        for frame in 0..frames {
            let gain = self.fade.advance();
            for channel in 0..self.other.channels() {
                let new = self.other.ch(channel).get(frame).copied().unwrap_or(0.0);
                if let Some(x) = output.ch_mut(channel).get_mut(frame) {
                    *x += (new - *x) * gain;
                }
            }
        }
        if self.fade.is_open()
            && let Some((next, _)) = self.next.take()
        {
            let old = std::mem::replace(&mut self.current, next);
            // There is room, see above. If not, a leak is better than freeing memory in the callback.
            if let Err(rtrb::PushError::Full(old)) = self.old.push(old) {
                std::mem::forget(old);
            }
        }
        works && next_works
    }
}
