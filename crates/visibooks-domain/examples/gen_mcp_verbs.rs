//! Prints the generated `docs/mcp-verbs.md` table to stdout.
//!
//! Run: `cargo run -p visibooks-domain --example gen_mcp_verbs > docs/mcp-verbs.md`

fn main() {
    print!("{}", visibooks_domain::verb_map::render_markdown());
}
