use std::{fs, path::Path};

use serde::Deserialize;
use similar::TextDiff;

use crate::responses::FunctionOutput;

use super::Tool;

#[derive(Deserialize)]
struct EditToolArgs {
    path: String,
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

pub struct EditTool;

impl Tool for EditTool {
    fn name(&self) -> &str {
        "edit"
    }

    fn json(&self) -> serde_json::Value {
        serde_json::json! {
            {
                "type": "function",
                "strict": false,
                "name": "edit",
                "description": "Replace an exact string in a file. The `old_string` must match a byte sequence in the file exactly once unless `replace_all` is true. Returns a replacement summary followed by a unified diff. In codemode, use String.raw for literal backslashes or take old_string directly from tools.read({path}).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "path to the file"
                        },
                        "old_string": {
                            "type": "string",
                            "description": "Exact text to find. Must be unique unless replace_all is set."
                        },
                        "new_string": {
                            "type": "string",
                            "description": "replacement text"
                        },
                        "replace_all": {
                            "type": "boolean",
                            "description": "replace every occurrence instead of requiring uniqueness"
                        },
                    },
                    "required": ["path", "old_string", "new_string"]
                }
            }
        }
    }

    fn call(&mut self, args: &str) -> anyhow::Result<FunctionOutput> {
        let args: EditToolArgs = serde_json::from_str(args)?;
        let path = Path::new(&args.path);
        let content = fs::read_to_string(path)?;
        let count = content.matches(&args.old_string).count();

        anyhow::ensure!(count > 0, "old_string not found in {}", path.display());
        anyhow::ensure!(
            args.replace_all || count == 1,
            "old_string occurs {count} times in {}; set replace_all=true or provide more context",
            path.display()
        );

        let new_content = content.replace(&args.old_string, &args.new_string);
        if content == new_content {
            return Ok(FunctionOutput::Text(
                "no changes made (old_string and new_string are identical)".into(),
            ));
        }

        fs::write(path, &new_content)?;

        let diff = TextDiff::from_lines(&content, &new_content)
            .unified_diff()
            .to_string();
        let noun = if count == 1 {
            "occurrence"
        } else {
            "occurrences"
        };
        Ok(FunctionOutput::Text(format!(
            "Replaced {count} {noun} in {}\n{diff}",
            path.display()
        )))
    }
}
