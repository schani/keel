# Keel for Zed

Syntax highlighting, bracket matching, indentation, outline symbols, and SQL injection (`sql"""..."""`) for `.keel` files in Zed.

## Installing in Zed

In Zed, run `zed: install dev extension` from the command palette and select this `tools/zed-keel` directory.

## Regenerating the parser

From `tools/zed-keel/grammar/`:

```bash
npx --yes tree-sitter-cli@0.25.10 generate --abi 14
npx --yes tree-sitter-cli@0.25.10 test
```

Commit the regenerated files and update `rev` under `[grammars.keel]` in `extension.toml` to that commit.
