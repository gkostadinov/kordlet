//! Rendering prompts from kit templates.

use kordlet_domain::{PromptKey, PromptVars, Prompts, Rendered};

use crate::format::Kit;

#[allow(unused)]
impl Prompts for Kit {
    fn render(&self, key: PromptKey, vars: &PromptVars) -> Rendered {
        todo!()
    }

    fn data(&self, path: &str) -> Option<&str> {
        todo!()
    }

    fn data_paths(&self, prefix: &str) -> Vec<&str> {
        todo!()
    }
}
