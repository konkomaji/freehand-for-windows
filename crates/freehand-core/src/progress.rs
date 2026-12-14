//! Opt-in progress reminder tracker after consecutive silent tool-only responses.

use std::time::Instant;

pub const SILENT_RESPONSES: u32 = 5;
pub const SILENT_SECONDS: f64 = 60.0;
pub const MAX_REMINDERS: u32 = 3;

pub const PROMPT: &str = "\n## Progress updates\nBefore your first tool call, state in one sentence what you are about to do. While working, give short updates at\nkey moments: when you find something, change direction, or hit a blocker. Brief is good; silent is not. One sentence\nper update is almost always enough. Use the person's language.\nShare useful findings, decisions and next steps, not your internal deliberation. Group related operations into one\nupdate rather than narrating each tool call. Do not invent progress or repeat an update when nothing has changed.\nBefore a lengthy operation, briefly say what you are doing and why. If work remains, include your update with your\nnext tool call in the same response: a reply without a tool call ends your turn. Finish with the result, not a promise\nto keep working.\n";

pub const REMINDER: &str = "[harness] The user hasn't heard from you in a while. As you continue, keep them updated when there's something to tell: a finding, a change of plan, or a blocker. One short sentence is enough; don't narrate internal deliberation or invent progress. If work remains, include the update with your next tool call in the same response.";

#[derive(Debug, Clone)]
pub struct Reminder {
    silent_responses: u32,
    reminders_sent: u32,
    last_spoken_at: Instant,
}

impl Default for Reminder {
    fn default() -> Self {
        Self::new()
    }
}

impl Reminder {
    pub fn new() -> Self {
        Self {
            silent_responses: 0,
            reminders_sent: 0,
            last_spoken_at: Instant::now(),
        }
    }

    /// Resets turn counters when user speaks.
    pub fn reset_turn(&mut self) {
        self.silent_responses = 0;
        self.reminders_sent = 0;
        self.last_spoken_at = Instant::now();
    }

    /// Records a model response; returns a gentle reminder note if enabled & silent streak crossed threshold.
    pub fn record(&mut self, enabled: bool, had_user_facing_text: bool) -> Option<&'static str> {
        if had_user_facing_text {
            self.silent_responses = 0;
            self.last_spoken_at = Instant::now();
            return None;
        }
        self.silent_responses += 1;
        if !enabled || self.reminders_sent >= MAX_REMINDERS {
            return None;
        }
        let elapsed = self.last_spoken_at.elapsed().as_secs_f64();
        if self.silent_responses >= SILENT_RESPONSES || elapsed >= SILENT_SECONDS {
            self.reminders_sent += 1;
            self.silent_responses = 0;
            self.last_spoken_at = Instant::now();
            return Some(REMINDER);
        }
        None
    }
}
