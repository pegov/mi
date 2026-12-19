use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use crate::tool::{Tool, ToolHandle};

#[derive(Default)]
pub struct Tools {
    pub defs: Vec<serde_json::Value>,
    pub map: HashMap<String, ToolHandle>,
}

impl Tools {
    pub fn push(&mut self, tool: Box<dyn Tool + Send>) {
        self.defs.push(tool.json());
        self.map
            .insert(tool.name().to_owned(), Arc::new(Mutex::new(tool)));
    }

    pub fn get(&self, name: &str) -> Option<ToolHandle> {
        self.map.get(name).cloned()
    }
}

macro_rules! make_tools {
    ($($tool:expr),+ $(,)?) => {{
        let mut tools = $crate::tool::Tools::default();
        $(tools.push(Box::new($tool));)+
        tools
    }};
}

pub(crate) use make_tools;
