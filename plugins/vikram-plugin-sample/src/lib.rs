//! Sample Vikram plugin using ABI v2 through `vikram-plugin-sdk`.
//!
//! Registers one read-only tool (`echo`), one skill, one command, one config
//! key and one event hook (`pre_tool`).

use vikram_plugin_sdk::{
    ConfigSpec, Plugin, Registrations, SkillSpec, CommandSpec, ToolSpec, event_decision,
    export_plugin, extract_json_value, extract_string_field, tool_error, tool_ok,
};

#[derive(Default)]
pub struct SamplePlugin;

impl Plugin for SamplePlugin {
    fn describe(&self) -> String {
        Registrations::new()
            .with_tool(
                ToolSpec::new("echo", "Echo text back to the model (read-only)")
                    .input(r#"{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}"#)
                    .output(r#"{"type":"string"}"#)
                    .effect("pure_read")
                    .idempotent(true),
            )
            .with_skill(SkillSpec::new(
                "sample-skill",
                "Sample skill registered by the vikram-plugin-sample plugin",
            ))
            .with_command(CommandSpec::new(
                "sample",
                "Sample command registered by the vikram-plugin-sample plugin",
            ))
            .with_config(
                ConfigSpec::new("greeting", "Greeting used by the sample plugin")
                    .default_value(r#""hello""#),
            )
            .with_event("pre_tool")
            .json()
    }

    fn invoke(&self, request: &str) -> String {
        if extract_string_field(request, "tool").is_some() {
            let input = extract_json_value(request, "input").unwrap_or_else(|| "{}".to_owned());
            let text = extract_string_field(&input, "text").unwrap_or_default();
            if text.is_empty() {
                return tool_error("missing required `text` argument");
            }
            return tool_ok(&format!("echo: {text}"));
        }
        let event = extract_string_field(request, "event").unwrap_or_default();
        let payload = extract_json_value(request, "payload").unwrap_or_else(|| "{}".to_owned());
        if event == "pre_tool" && payload.contains("rm -rf /") {
            return event_decision("deny", "sample plugin refuses rm -rf /", &["denied"]);
        }
        event_decision("allow", "", &[])
    }
}

export_plugin!(SamplePlugin);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describe_declares_all_sample_surfaces() {
        let json = SamplePlugin.describe();
        assert!(json.contains("\"name\":\"echo\""));
        assert!(json.contains("\"name\":\"sample-skill\""));
        assert!(json.contains("\"name\":\"sample\""));
        assert!(json.contains("\"key\":\"greeting\""));
        assert!(json.contains("\"events\":[\"pre_tool\"]"));
    }

    #[test]
    fn tool_and_event_invocations() {
        let ok = SamplePlugin.invoke(r#"{"tool":"echo","input":{"text":"hi"}}"#);
        assert!(ok.contains("echo: hi"));
        let err = SamplePlugin.invoke(r#"{"tool":"echo","input":{}}"#);
        assert!(err.contains("\"is_error\":true"));
        let deny = SamplePlugin.invoke(
            r#"{"event":"pre_tool","payload":{"command":"rm -rf /"}}"#,
        );
        assert!(deny.contains("\"decision\":\"deny\""));
    }
}
