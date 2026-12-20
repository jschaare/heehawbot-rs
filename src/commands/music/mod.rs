pub mod clear;
pub mod join;
pub mod leave;
pub mod pause;
pub mod play;
pub mod queue;
pub mod resume;
pub mod skip;

use crate::components::{embed::truncate, player::Outcome};

fn describe(outcome: Outcome, done: &str) -> String {
    match outcome {
        Outcome::Done(title) => format!("{done} {}", truncate(&title, 256)),
        Outcome::NothingPlaying => "Nothing is playing".to_string(),
        Outcome::AlreadyEnded => "That song had already ended".to_string(),
    }
}
