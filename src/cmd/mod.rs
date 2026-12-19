pub mod image;
pub mod opencode;
pub mod openrouter;

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

pub use image::ImageModel;
pub use opencode::{OpenCodeModel, OpenCodeReasoning};
pub use openrouter::{OpenRouterModel, OpenRouterReasoning};

#[derive(Parser)]
#[command(version, about, long_about = None)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, clap::Args)]
pub struct ChatArgs {
    #[arg(
        long,
        num_args = 0..=1,
        default_missing_value = "true",
        require_equals = true,
        help = "Summarize using the conversation prefix for prompt caching (default: true; config: compaction.cache_aware)"
    )]
    pub cache_aware_compaction: Option<bool>,
    #[arg(
        long,
        value_name = "PERCENT",
        help = "Compact when this percentage of the context window is used (default: 45; config: compaction.compact_at_percent)"
    )]
    pub compaction_at_percent: Option<u64>,
    #[arg(short = 's', long, help = "Enable web search and fetch tools")]
    pub with_search: bool,
    #[arg(long, visible_alias = "imgt", help = "Enable the read_image tool")]
    pub image_tool: bool,
    #[arg(
        long,
        value_enum,
        default_value = "deepseek",
        help = "Provider for web search and fetch"
    )]
    pub search_provider: SearchProvider,
    #[arg(
        long,
        num_args = 0..=1,
        default_missing_value = "",
        value_name = "PROMPT",
        help = "Read the prompt from stdin and print only the final answer"
    )]
    pub oneshot: Option<String>,
    #[arg(
        long,
        num_args = 0..=1,
        default_missing_value = "",
        require_equals = true,
        value_name = "ID",
        help = "Resume the latest session, or the session with the given ID"
    )]
    pub resume: Option<String>,
    #[arg(long)]
    pub show_reasoning: bool,
    #[arg(long, visible_alias = "sto")]
    pub show_tool_output: bool,
    #[arg(
        long,
        visible_alias = "unmt",
        help = "Show each tool call on its own line"
    )]
    pub unmerge_tools: bool,
    #[arg(short, long)]
    pub profile: Option<String>,
    #[arg(long, visible_alias = "spp")]
    pub system_prompt_preset: Vec<String>,
    #[arg(long, visible_alias = "ddsp")]
    pub disable_default_system_prompt: bool,
    #[arg(long, visible_alias = "iram")]
    pub ignore_root_agents_md: bool,
}

#[derive(Clone, Debug, ValueEnum)]
pub enum SearchProvider {
    Deepseek,
}

#[derive(Debug, Subcommand)]
pub enum SessionCommand {
    Latest {
        #[arg(short = 'n', default_value_t = 5)]
        n: usize,
        #[arg(short = 's', long, value_name = "SEARCH")]
        search: Option<String>,
        #[arg(long)]
        no_header: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum Command {
    Session {
        #[command(subcommand)]
        command: SessionCommand,
    },
    Local {
        #[command(flatten)]
        chat: ChatArgs,
    },
    #[command(name = "deepseek", alias = "ds")]
    DeepSeek {
        #[arg(short, long, value_enum)]
        reasoning: Option<OpenRouterReasoning>,
        #[command(flatten)]
        chat: ChatArgs,
    },
    #[command(name = "opencode", visible_alias = "oc")]
    OpenCode {
        #[arg(short, long, value_enum, default_value = "deepseek-v4.1-flash")]
        model: OpenCodeModel,
        #[arg(short, long, visible_alias = "r", value_enum)]
        reasoning: Option<OpenCodeReasoning>,
        #[command(flatten)]
        chat: ChatArgs,
    },
    #[command(name = "openrouter", alias = "or")]
    OpenRouter {
        #[arg(short, long, value_enum)]
        model: Option<OpenRouterModel>,
        #[arg(short, long, value_enum)]
        reasoning: Option<OpenRouterReasoning>,
        #[command(flatten)]
        chat: ChatArgs,
    },
    #[command(name = "image-gen")]
    ImageGen {
        #[arg(long, value_enum, default_value = "bytedance-seed/seedream-4.5")]
        model: ImageModel,

        #[arg(long)]
        prompt: String,

        #[arg(long, default_value = "2K")]
        resolution: String,

        #[arg(long, default_value = "16:9")]
        aspect_ratio: String,

        #[arg(long, help = "Output directory, created if missing")]
        output: PathBuf,

        #[arg(
            long,
            help = "File name without extension; extension follows the returned media type"
        )]
        output_name: String,

        #[arg(long, num_args = 1..)]
        input_reference_path: Vec<String>,
    },
    Jev,
    #[command(name = "mcp-http-server")]
    McpHttpServer,
    #[command(name = "mcp-server")]
    McpServer,
    #[command(name = "mcp-client")]
    McpClient,
}
