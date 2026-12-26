use std::{
    io,
    sync::{Arc, Mutex},
    thread,
};

use rustix::process::{Pid, Signal, kill_process, kill_process_group};
use signal_hook::iterator;

use crate::error::{Error, Result};

/// Somebody wants to end this process. The programs that it started hear of it too, and it cleans up before it ends.
pub struct Signals(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    got: Vec<i32>,
    group: Option<Pid>,
}

impl State {
    fn pass_on(&self, signal: i32) {
        if let (Some(group), Some(signal)) = (self.group, Signal::from_named_raw(signal)) {
            // it has just been started, and has no group yet
            let _ = kill_process_group(group, signal).or_else(|_| kill_process(group, signal));
        }
    }
}

impl Signals {
    pub fn listen(signals: &[i32]) -> io::Result<Self> {
        let state = Arc::new(Mutex::new(State::default()));
        let (mut coming, shared) = (iterator::Signals::new(signals)?, state.clone());
        thread::spawn(move || {
            for signal in coming.forever() {
                let mut state = shared.lock().unwrap();
                state.got.push(signal);
                state.pass_on(signal);
            }
        });
        Ok(Self(state))
    }

    /// For work between the programs, which can stop at any point.
    pub fn check(&self) -> Result<()> {
        self.0.lock().unwrap().got.first().map_or(Ok(()), |signal| Err(Error::Stopped(*signal)))
    }

    /// From now on this group of processes gets every signal, and those that came before.
    pub fn pass_to(&self, group: Option<Pid>) {
        let mut state = self.0.lock().unwrap();
        state.group = group;
        state.got.iter().for_each(|signal| state.pass_on(*signal));
    }
}
