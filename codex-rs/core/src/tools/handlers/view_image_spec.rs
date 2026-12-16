use codex_protocol::models::VIEW_IMAGE_TOOL_NAME;
use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolSpec;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewImageToolOptions {
    pub supports_audio: bool,
    pub can_request_original_image_detail: bool,
    pub unified_image_budget: bool,
    pub(crate) environment_id_description: Option<&'static str>,
}

pub fn create_view_image_tool(options: ViewImageToolOptions) -> ToolSpec {
    let (description, path_description) = if options.supports_audio {
        (
            "Read a local image or audio file (WAV, MP3, M4A, WebM, OGG) into the model's context.",
            "Local filesystem path to an image or audio file.",
        )
    } else {
        (
            "View a local image file from the filesystem when visual inspection is needed. Use this for images already available on disk.",
            "Local filesystem path to an image file.",
        )
    };
    let mut properties = BTreeMap::from([(
        "path".to_string(),
        JsonSchema::string(Some(path_description.to_string())),
    )]);
    if options.can_request_original_image_detail && !options.unified_image_budget {
        properties.insert(
            "detail".to_string(),
            JsonSchema::string_enum(
                vec![json!("high"), json!("original")],
                Some(
                    "Image detail level. Defaults to `high`; use `original` to preserve exact resolution.".to_string(),
                ),
            ),
        );
    }
    if let Some(description) = options.environment_id_description {
        properties.insert(
            "environment_id".to_string(),
            JsonSchema::string(Some(description.to_string())),
        );
    }

    ToolSpec::Function(ResponsesApiTool {
        name: VIEW_IMAGE_TOOL_NAME.to_string(),
        description: description.to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(
            properties,
            Some(vec!["path".to_string()]),
            Some(false.into()),
        ),
        output_schema: Some(view_image_output_schema(options).into()),
    })
}

fn view_image_output_schema(options: ViewImageToolOptions) -> Value {
    let mut schema = json!({
        "type": "object",
        "properties": {
            "image_url": {
                "type": "string",
                "description": "Data URL for the loaded image."
            }
        },
        "required": ["image_url"],
        "additionalProperties": false
    });
    if !options.unified_image_budget {
        schema["properties"]["detail"] = json!({
            "type": "string",
            "enum": ["high", "original"],
            "description": format!("Image detail hint returned by {VIEW_IMAGE_TOOL_NAME}. Returns `high` for default resized behavior or `original` when original resolution is preserved.")
        });
        schema["required"] = json!(["image_url", "detail"]);
    }
    if options.supports_audio {
        return json!({"oneOf": [schema, {
            "type": "object",
            "properties": {
                "audio_url": { "type": "string", "description": "Data URL for the loaded audio." }
            },
            "required": ["audio_url"],
            "additionalProperties": false
        }]});
    }
    schema
}
