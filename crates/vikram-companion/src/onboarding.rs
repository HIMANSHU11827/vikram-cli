#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntroState {
    Welcome,
    AskName,
    Done,
}

pub struct IntroFlow {
    pub state: IntroState,
}

impl IntroFlow {
    pub fn new() -> Self {
        Self { state: IntroState::Welcome }
    }
    pub fn advance(&mut self) {
        self.state = match self.state {
            IntroState::Welcome => IntroState::AskName,
            IntroState::AskName => IntroState::Done,
            IntroState::Done => IntroState::Done,
        };
    }
}

impl Default for IntroFlow {
    fn default() -> Self {
        Self::new()
    }
}