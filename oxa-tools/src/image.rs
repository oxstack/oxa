//! Media tools use the same pinned workspace paths and access policy as file tools.
use base64::{engine::general_purpose::STANDARD, Engine};
use oxa_engine::media::{multipart, Media};
use oxa_proto::{Access, Exposure, Source, Tool, ToolClass, ToolCtx, ToolOutput, ToolSpec};
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    sync::Arc,
};

pub struct ImageTool {
    client: Media,
    spec: ToolSpec,
    edit: bool,
    default: Option<String>,
}
pub fn tools(client: Media, configured: Option<String>, mut choices: Vec<String>) -> Vec<Arc<dyn Tool>> {
    let default = configured.or_else(|| choices.first().cloned());
    let models = if choices.len() > 1 {
        choices.sort_unstable();
        format!(
            " Models: {}. Omit model for the default ({}).",
            choices.join(", "),
            default.as_deref().unwrap()
        )
    } else {
        String::new()
    };
    [false, true]
        .into_iter()
        .map(|edit| {
            let mut schema = json!({
                "type":"object",
                "properties":{"prompt":{"type":"string"},"model":{"type":"string"}},
                "required":["prompt"],"additionalProperties":false
            });
            if edit {
                schema["properties"]["image"] = json!({"type":"string","description":"Workspace PNG path"});
                schema["required"] = json!(["prompt", "image"]);
            }
            let spec = ToolSpec {
                name: if edit { "edit_image" } else { "generate_image" }.into(),
                description: String::from(if edit {
                    "Send an existing PNG and prompt to the image model. Save a new PNG."
                } else {
                    "Generate a PNG from a prompt in output/."
                }) + &models,
                class: ToolClass::Write,
                source: Source::Builtin,
                exposure: Exposure::Direct,
                schema_json: schema.to_string(),
            };
            Arc::new(ImageTool {
                client: client.clone(),
                default: default.clone(),
                edit,
                spec,
            }) as Arc<dyn Tool>
        })
        .collect()
}

impl Tool for ImageTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }
    fn access(&self, args: &Value, cx: &ToolCtx) -> Result<Vec<Access>, String> {
        let mut access = vec![Access::Write(cx.cwd.join("output"))];
        if self.edit {
            access.push(Access::Read(crate::resolve_tool_path(
                cx,
                args["image"].as_str().ok_or("Missing image")?,
            )))
        }
        if !oxa_proto::is_loopback_host(&self.client.url.host) {
            access.push(Access::Net {
                host: self.client.url.host.clone(),
            })
        }
        Ok(access)
    }
    fn run(&self, args: &Value, cx: &ToolCtx, report: &mut dyn FnMut(&str)) -> ToolOutput {
        report("Requesting image · chat may hibernate");
        match self.request(args, cx) {
            Ok(s) => ToolOutput::ok(s),
            Err(e) => ToolOutput::error(e.to_string()),
        }
    }
}
impl ImageTool {
    fn request(&self, a: &Value, cx: &ToolCtx) -> Result<String, Box<dyn std::error::Error>> {
        let prompt = a["prompt"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or("Missing prompt")?;
        let model = match a["model"].as_str().or(self.default.as_deref()) {
            Some(m) => m.to_owned(),
            None => self.client.model(&["image"])?,
        };
        let bytes = if self.edit {
            let path = crate::resolve_tool_path(cx, a["image"].as_str().ok_or("Missing image")?);
            let mut data = Vec::new();
            let mut file = crate::checked::open(cx, &path)?;
            if !file.metadata()?.is_file() {
                return Err("Expected an image file".into());
            }
            file.read_to_end(&mut data)?;
            if !data.starts_with(b"\x89PNG\r\n\x1a\n") {
                return Err("Expected PNG input".into());
            }
            let (kind, body) = multipart(
                &[("model", &model), ("prompt", prompt)],
                "image",
                "input.png",
                "image/png",
                &data,
            );
            self.client
                .send_with_cancel("/images/edits", &kind, &body, cx.cancel)?
        } else {
            self.client.send_with_cancel(
                "/images/generations",
                "application/json",
                &serde_json::to_vec(&json!({"model":model,"prompt":prompt,"response_format":"b64_json"}))?,
                cx.cancel,
            )?
        };
        let response: Value = serde_json::from_slice(&bytes)?;
        let png = STANDARD.decode(
            response["data"][0]["b64_json"]
                .as_str()
                .ok_or("Expected data[0].b64_json")?,
        )?;
        if !png.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Err("Expected PNG output".into());
        }
        if cx.cancel.is_cancelled() {
            return Err("Canceled".into());
        }
        let output = cx.cwd.join("output");
        let dir = crate::checked::open_dir_chain(cx.checked_real(&output).unwrap_or(&output), true)?;
        let name = format!("image-{}.png", oxa_engine::new_idem_key());
        let mut file = crate::checked::create_new_in(&dir, &name, 0o600)?;
        if let Err(e) = file.write_all(&png) {
            let _ = crate::checked::unlink_in(&dir, std::ffi::OsStr::new(&name));
            return Err(e.into());
        }
        Ok(json!({"path":format!("output/{name}"),"bytes":png.len(),"model":model}).to_string())
    }
}
