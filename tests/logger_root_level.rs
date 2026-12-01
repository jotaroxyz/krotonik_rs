use krotonik::logger::{LogLevel, root, set_root_level};

#[test]
fn root_override_before_first_access_is_inherited() {
    let environment_level = std::env::var("LOG_LEVEL")
        .ok()
        .and_then(|value| LogLevel::parse(&value))
        .unwrap_or(LogLevel::Info);
    let override_level = if environment_level == LogLevel::Debug {
        LogLevel::Warn
    } else {
        LogLevel::Debug
    };

    set_root_level(override_level);

    assert_eq!(root().scope("test").level(), override_level);
}
