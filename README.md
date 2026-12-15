# VisiBooks

Open-source, spreadsheet-first double-entry accounting. Integer cents, immutable posted entries, period controls,
an audit trail on every write, and agents as first-class users through MCP.

Status: early. The rebuild plan is tracked in [issues](https://github.com/VisiOffice/VisiBooks/issues) by phase.

## Develop

```
docker compose up -d --wait
set -a; . ./.env.example; set +a
cargo test --workspace
cargo run -p visibooks-server -- --dev-auth
```

See [AGENTS.md](AGENTS.md) for the rules the code follows.

## License

AGPL-3.0. See [LICENSE](LICENSE).
