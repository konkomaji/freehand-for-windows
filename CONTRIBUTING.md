# Contributing

Issues and pull requests are welcome. [Known problems](docs/upstream-comparison.md#known-problems) is a good place to
find work.

## Before you open a pull request

```powershell
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo test --workspace --locked
node --test tests/web/md_fence.test.js
```

Setup and code layout are in the [Developer guide](docs/development.md).

## Rules

1. **Keep the design small.** Do not add plan modes, extra model tools or approval prompts. The model decides how to
   work.
2. **Test changes in behaviour.** Tests use local mock servers and never call a real API.
3. **Release Win32 handles** through a type that frees them on drop.
4. **Never commit secrets**, including `auth.json` and real tokens in test data.
5. **Keep the docs true.** If behaviour changes, update the guide that describes it. Do not document what the code does
   not do.
