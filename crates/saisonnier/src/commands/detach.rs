use crate::tmux;
use anyhow::Result;
use clap::Args;

#[derive(Args, Debug, Clone, Default)]
pub struct DetachArgs {}

pub fn execute(_args: &DetachArgs) -> Result<()> {
    tmux::detach_current_client()
}
