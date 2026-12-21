use clap::Args;
#[derive(Args)]
pub struct Snapshot {
    #[arg(long, short, required_unless_present = "all", conflicts_with = "all")]
    pub(super) mount: Vec<String>,
    #[arg(long)]
    all: bool,
    #[arg(long)]
    pub(super) name: String,
    #[arg(long)]
    pub(super) skip_unchanged: bool,
}
