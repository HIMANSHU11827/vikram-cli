#[derive(Debug, Clone)]
pub struct Identity {
    pub user_name: Option<String>,
}

impl Identity {
    pub fn new(user_name: Option<String>) -> Self {
        Self { user_name }
    }
    pub fn fold_name(&self) -> String {
        self.user_name
            .clone()
            .unwrap_or_else(|| "friend".to_string())
    }
}
