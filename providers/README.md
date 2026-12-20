# Web Providers

The three providers below are bundled with their manifests and DOM scripts. Claude and ChatGPT are experimental.

| ID | Multi-account | Support |
|---|---|---|
| `gemini-web` | Yes (1 Account = 1 Chrome Profile & Port) | Native Gemini integration: uploads, images, usage, and conversation management |
| `claude-web` | Yes (1 Account = 1 Chrome Profile & Port) | Model selection, usage, and `--thinking low\|medium\|high\|extra\|max` |
| `chatgpt-web` | Yes (1 Account = 1 Chrome Profile & Port) | Free Auto/Think (`--thinking standard\|think`) and paid model selection |

## Sign In and Run

```sh
vxc account add gemini-web --id work --label "Work Gmail"
vxc account login work
vxc account login claude-web
vxc --provider claude-web
vxc account list
vxc account use work
```

Use any provider ID above, or `--account TARGET` (account ID, label, email, or unique email prefix). Every Web account owns an isolated Chrome profile (`<VOLVOXCODE_HOME>/profiles/<account_id>/`) and a dedicated CDP port launched lazily on demand, so multiple accounts can stay signed in and open simultaneously. In the TUI, `/provider` selects or sets up a provider, and `/account` manages accounts and their web browser sessions (`login`, `view`, `hide`, `refresh`, `status`, `add`, `rename`, `remove`, `clear-history`). For full CLI options, see `vxc account --help`.

## Updating DOM Scripts Without Rebuilding

Place overrides on the browser host under `<VOLVOXCODE_HOME>/providers/<id>/` (default `~/.volvoxcode/providers/`):

```text
~/.volvoxcode/providers/gemini-web/
  provider.json
  scripts/driver.js
```

Only changed files are needed; a whole provider directory can also be copied or symlinked here.

| Change | Loading behavior |
|---|---|
| DOM scripts | Read on use; no rebuild or restart. Lookup: `scripts/<name>`, then `<name>`, then bundled file |
| `provider.json` | Read at daemon startup; restart after editing. Precedence: external directory, persisted registration, bundled defaults |

Explicit manifest script directories and inline scripts keep their priority. `vxc provider add PATH --login` installs or updates a scripted provider from another directory, storing a manifest snapshot; later source-file edits do not update it until you run `vxc provider add PATH` again.

Gemini keeps its native implementation. Use the startup override directory for its settings; only `inline_prompt_chars` configures built-in Gemini.

## Prompt Attachment Threshold

Set this top-level field in the provider's `provider.json`, then restart the browser daemon:

```json
"inline_prompt_chars": 8000
```

The default is 8,000 Unicode characters. Messages above it use text attachments (`volvoxcode-prompt-*.txt`, or `volvoxcode-context-*.txt` when splitting oversized first-turn context on providers with `inline_first_turn_prompt: true` — enabled natively on `gemini-web`, and configurable via `capabilities.inline_first_turn_prompt` on scripted providers); an exact-length message stays inline. `0` attaches every nonempty prompt. Providers with `inline_first_turn_prompt: false` (e.g. `claude-web`, `chatgpt-web`) always attach the initial prompt when uploads are supported; providers without uploads use inline text.

For Gemini, copy [gemini-web/provider.json](gemini-web/provider.json) into the override directory before editing `inline_prompt_chars` (its built-in capabilities remain native). New agent runs, including resumed chats, receive the setting. See [attachment limits](../docs/usage.md#native-attachments-and-images) and the [manifest schema](../src/provider/manifest.rs).
