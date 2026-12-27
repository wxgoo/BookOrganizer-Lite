//! 独立工具运行设置：仅用于可选的在线元数据核对。
#[derive(Clone, Default, Debug)]
pub struct Settings {
    pub google_books_key: String,
}

impl Settings {
    pub fn from_env_or_config(key: String) -> Self {
        Self { google_books_key: key }
    }
}
