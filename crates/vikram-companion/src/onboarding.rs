use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntroState {
    #[default]
    Welcome,
    AskName,
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntroFlow {
    #[serde(default)]
    pub state: IntroState,
}

impl IntroFlow {
    pub fn new() -> Self {
        Self {
            state: IntroState::Welcome,
        }
    }
    pub fn advance(&mut self) {
        self.state = match self.state {
            IntroState::Welcome => IntroState::AskName,
            IntroState::AskName => IntroState::Done,
            IntroState::Done => IntroState::Done,
        };
    }
    pub fn is_done(&self) -> bool {
        self.state == IntroState::Done
    }
}

impl Default for IntroFlow {
    fn default() -> Self {
        Self::new()
    }
}
