# Choosing an AI model: on site or hosted

[MCP](mcp.md) works with any client and any model, so where the model runs is your choice, and it decides where the plant's data goes:

| Setup | The model runs | What leaves the site | |
|---|---|---|---|
| [A model on site](#a-model-on-site) | On your own computer, from open weights | Nothing | Tested |
| [A client on site, a hosted model](#a-client-on-site-a-hosted-model) | At a provider (Anthropic, OpenAI and the like) | Your questions, and every tool answer the model asks for | From the providers' documentation |
| [The provider calls the server](#the-provider-calls-the-server) | At a provider | The same, and the provider can query the historian directly | From the providers' documentation; not advised |

In all three, give the client a [`read` token](agents.md#start-with-a-read-token) of its own: the model then has no tool that writes, whatever it decides to do. A `read` token reads every tag and cannot be limited to some of them, so the choice of setup covers the whole plant's data. [Running an agent safely](agents.md) covers the rest.

"Tested" means run on 2026-12-26 against VajraDB 0.12.0, over HTTPS with a `read` token; where a run differed from what is written here, the text says so. The hosted setups were not run: they are what the providers' public pages said on 2026-12-24, and those change.

## A model on site

![You, the MCP client (goose or opencode), the model run by Ollama and VajraDB are all on your site. The client passes your question and VajraDB's tool answers to the model, and the model's tool calls to VajraDB's /mcp with a read token. Nothing crosses the internet](../images/model-on-site.svg)

A site without internet, or one whose data must not leave, runs an open-weight model itself. It takes two programs besides VajraDB: something that runs the model, here [Ollama](https://ollama.com), and an MCP client that passes the model's requests to VajraDB, here [goose](https://github.com/aaif-goose/goose) or [opencode](https://opencode.ai), both open source.

### 1. Run a model

Install Ollama on the computer that will run the model, and [turn off its hosted models](https://docs.ollama.com/faq), so that a model named `...:cloud` cannot be picked by mistake and send your data out. For Ollama as a systemd service, `systemctl edit ollama`:

```ini
[Service]
Environment="OLLAMA_NO_CLOUD=1"
```

Restart it (`systemctl restart ollama`), then download a model (the only step that needs the internet; on a site without it, download on another computer and copy Ollama's models folder) and make a version of it with settings for this use:

```sh
ollama pull gpt-oss:20b
cat > Modelfile <<'EOF'
FROM gpt-oss:20b
PARAMETER num_ctx 32768
PARAMETER num_thread 16
EOF
ollama create plant -f Modelfile
```

- **`num_ctx`**, the context, is how much the model can hold at once, in tokens (pieces of words). Without a large GPU, Ollama's default is 4,096, less than VajraDB's tool descriptions and one question can need. Our runs used 16,384, and that was too little: with opencode, whose first question already began with about 9,500 tokens, the 9B model lost the question "why" to a full context. Take 32,768, or 16,384 if memory is short.
- **`num_thread`** matters only without a GPU. Ollama picked 4 of our computer's 24 cores by itself; we set 16 for the runs below. The computer was too busy to measure what that gained, so compare a few values on yours.

Leave Ollama listening on `127.0.0.1`, its default, with the client on the same computer. It has no tokens of its own: if others must reach it, put it behind something that checks who they are.

### 2. Connect a client

Make the token on the server, as in [Start with a read token](agents.md#start-with-a-read-token), and hand it to the client in the `VAJRADB_TOKEN` variable. If the server's certificate comes from a private CA, both clients take its file from a variable too:

```sh
export VAJRADB_TOKEN="$(cat read.token)"
export SSL_CERT_FILE=/etc/vajradb/ca.pem         # goose
export NODE_EXTRA_CA_CERTS=/etc/vajradb/ca.pem   # opencode
```

General-purpose clients also give the model a shell, file editing and web access, on the computer they run on. **Turn those off**: a `read` token limits what the model does to the historian, not to that computer, and a web search carries what it searches for off the site. The files below do that and offer the model VajraDB's tools only (goose keeps one more, which loads its own instructions).

**goose** (1.64.0), in `~/.config/goose/config.yaml`:

```yaml
GOOSE_PROVIDER: ollama
GOOSE_MODEL: plant
extensions:
  developer: {type: platform, name: developer, enabled: false, bundled: true}
  analyze: {type: platform, name: analyze, enabled: false, bundled: true}
  apps: {type: platform, name: apps, enabled: false, bundled: true}
  extensionmanager: {type: platform, name: extensionmanager, enabled: false, bundled: true}
  scheduler: {type: platform, name: scheduler, enabled: false, bundled: true}
  summon: {type: platform, name: summon, enabled: false, bundled: true}
  vajradb:
    type: streamable_http
    name: vajradb
    enabled: true
    uri: "https://historian.example.com:8650/mcp"
    headers:
      Authorization: "Bearer ${VAJRADB_TOKEN}"
    env_keys: [VAJRADB_TOKEN]
    timeout: 300
    available_tools: [browse, find_tags, describe_tag, snapshot, stats, recorded, plot, sql]
```

goose also fetches a public list of models from the internet when it starts, and works without it. Then `goose session` to talk to it, or `goose run -t "Which tags have stopped updating?"` for one question. `available_tools` offers the model only the tools named: fewer to choose from, and less to read before it answers. With goose's own tools and all of VajraDB's, the first question began with about 9,900 tokens to read; with the file above and seven tools, about 4,000.

**opencode** (2.6.7), in `opencode.jsonc` in the folder you start it from:

```json
{
  "$schema": "https://opencode.ai/config.json",
  "policies": [
    { "action": "provider.use", "resource": "*", "effect": "deny" },
    { "action": "provider.use", "resource": "ollama", "effect": "allow" }
  ],
  "permissions": [
    { "action": "*", "resource": "*", "effect": "deny" },
    { "action": "vajradb_*", "resource": "*", "effect": "allow" }
  ],
  "mcp": {
    "servers": {
      "vajradb": {
        "type": "remote",
        "url": "https://historian.example.com:8650/mcp",
        "oauth": false,
        "codemode": false,
        "headers": { "Authorization": "Bearer {env:VAJRADB_TOKEN}" }
      }
    }
  }
}
```

It finds Ollama's models by itself. `opencode mcp list` should say `vajradb connected` (the first call may say that no server is configured, while opencode starts: repeat it), and `opencode run -m ollama/plant:latest "Which tags have stopped updating?"` asks one question. The `policies` matter: without them opencode also offers models hosted by others, some needing no account, and choosing one sends the plant's data there. An older opencode may read them elsewhere and ignore them here without a word: 2.0.18, which the runs below used, wants them as `"experimental": { "policies": [...] }`. Check with `opencode models`, which should list `ollama/` models only (while opencode starts, the first call may list others: repeat it).

opencode also asks the model for a title for each new session before it answers. A model that thinks at length spends minutes on that without a GPU: give the title yourself, `opencode run --title "Stale tags" ...`.

### 3. Tell the model how to work

Both clients read a file named `AGENTS.md` in the folder they are started from. This is the one we used, for a data directory in milliseconds:

```text
You answer questions about a plant from its historian, through the vajradb tools.

- Find the tag first: find_tags with the words for it, such as "reactor outlet
  temperature". Then use the tag's name exactly as answered, such as "plant/area1/TI-101".
- Current value: snapshot. Highest, lowest or average over a time: stats, with interval
  3600000 for one row per hour. Do not use recorded for more than an hour.
- Give start and end as UTC timestamps, such as "2026-01-31T08:00:00Z".
- Every number and time in your answer must come from a tool's answer. If a tool finds nothing
  or fails, try fewer or other words, then say so. Never guess a value.
- Name the tag behind each number.
```

### Which models handle the tools

With goose 1.64.0 and opencode 2.0.18 set up as above, but Ollama (0.40.26) started by hand rather than as a service and with `num_ctx` 16384, on a computer with no GPU (16 AMD EPYC-Milan cores, 64 GB of memory), we asked three models the same six questions, once each, about a small made-up plant: 68 tags, eight of them with a week of readings, in which a reactor's cooling water failed one afternoon and one tag had stopped updating.

1. Which tags measure temperature in area 1?
2. What is the reactor outlet temperature right now?
3. What was its highest value on a given day, and when?
4. The average cooling water flow for each of six hours.
5. Which tags have stopped updating, and since when?
6. The outlet temperature rose on a given day: look at the other tags and say why.

| Model (its download) | Client | 1 | 2 | 3 | 4 | 5 | 6 | Time per question |
|---|---|---|---|---|---|---|---|---|
| Qwen 3.5 4B (`qwen3.5:4b`, 3.3 GB) | goose | yes | yes | yes | yes | yes | yes | 33 s to 2 min |
| | opencode | yes | yes | yes | yes | yes | no | 26 s to 2 min |
| Qwen 3.5 9B (`qwen3.5:9b`, 6.6 GB) | goose | yes | yes | yes | yes | yes | yes | 1 to 9 min |
| | opencode | yes | yes | yes | yes | yes | no | 39 s to 3 min |
| gpt-oss 20B (`gpt-oss:20b`, 14 GB) | goose | yes | yes | yes | yes | yes | invented | 33 s to 5 min |
| | opencode | yes | yes | yes | yes | yes | yes | 30 s to 3 min |

"Invented" means an answer with readings that no tool gave. opencode was given each session's title (`--title`), so the model did not spend minutes writing one. Questions 3, 4 and 6 said "yesterday" to the 4B model and gave the date to the others, which is a little easier. One try each shows what can go wrong, not how often.

- **Looking things up worked from 4B up**: finding a tag, its value now, its highest and when, averages per hour, the stale tag. All three models got all of it right in both clients. In an earlier test, on 2026-12-24 against VajraDB 0.10.3, whose MCP answers gave times as numbers and whose search wanted the exact phrase, the 4B model got two of these five questions right in goose, and the 9B model four.
- **Do not go smaller.** In that earlier test Granite 4 micro (3B), asked for the current temperature, 79 °C at the time, called tools that found nothing and answered "75.2 °C" in one run and "350 °C" in another, with no sign that it had made them up. We did not run it again.
- **Do not rely on any of them for "why".** Three of the six runs named the cooling water as the cause. In opencode both Qwen models had the readings and stopped without an answer, the 9B because its context was full. gpt-oss 20B in goose named the cooling water too, but under the feed flow's tag and with readings that no tool had given: check the numbers behind an explanation.
- **A larger model is not always the safer one.** gpt-oss 20B gave a sound explanation in opencode and an invented one in goose. In earlier runs it answered twice with the text of a tool call instead of an answer, and called live tags stale with a limit of its own choosing (`find_tags` no longer takes one, and in this run it did not). Try yours on questions whose answers you know.
- **Check an answer that matters** against the tag's trend on the [web page](web.md), and never let a model act on the plant.

### What hardware to plan for

The runs used no GPU. The times in the table are from a server with 16 AMD EPYC-Milan cores and 64 GB of memory, with nothing else running. On a laptop with an Intel Core Ultra 9 275HX (24 cores) and 62 GB, gpt-oss 20B read 60 to 100 tokens a second and wrote 13 to 19; the 9B model read about 80 to 105 and wrote 9 to 13; the 4B model wrote 14 to 22. Reading comes first, and the first question of a session has some 4,000 tokens of instructions and tool descriptions to read in goose, and 9,500 in opencode: a minute or two before anything happens. gpt-oss 20B writes faster than the smaller 9B model because it uses only a part of itself for each token (a "mixture of experts"): without a GPU, look for that kind.

- **Memory**: the model's download, plus a few GB for the context, plus what the computer already uses. For gpt-oss 20B that is 32 GB; for a 30B model, 64 GB with little else running.
- **Without a GPU**, expect minutes per question. That does for one person asking now and then, or a report made overnight, not for a conversation or several people.
- **For a conversation**, plan on a GPU whose own memory holds the model and its context: 16 GB or more for gpt-oss 20B, 24 to 32 GB for a 30B model. We did not test on one.
- **Use another computer than the historian's.** A model takes every core and much of the memory while it answers, which the server needs for the plant's readings.

## A client on site, a hosted model

![You, the MCP client and VajraDB are on your site; only the model is at the provider. Questions and tool answers cross the internet to the model, and tool calls and the answer come back. The calls to VajraDB's /mcp, and the token, stay on site](../images/model-hosted.svg)

A provider's larger models answer better and faster than what most sites can run. Run the MCP client on site and let it call the provider's API with the site's own key. The model never reaches the historian: it answers "call `stats` for this tag and range", the client makes that call from inside the plant's network, and sends the answer back to the model. VajraDB needs no opening to the internet; the client's computer needs HTTPS out to the provider only.

**What leaves the site** is what is in the conversation: your questions and instructions, the descriptions of VajraDB's tools, and the answer to every tool the model calls. Those answers hold tag names, descriptions, units, labels, values and times, for whatever the model chose to look at. `tags` and `browse` can list the whole catalog, and `connectors` answers connectors' files, with the addresses they connect to. The rest of the history, the token and the key to the historian stay. So:

- Decide first whether the plant's data may go to that provider at all. There is no telling it apart afterwards.
- Use an API key or business account in the site's name, not a person's own account: terms on training and retention differ. By their public pages on 2026-12-24, [OpenAI](https://developers.openai.com/api/docs/guides/your-data) does not train on API data unless you opt in, keeps abuse-monitoring logs for up to 30 days and, by default, the Responses API's stored state for 30 days; [Anthropic](https://privacy.claude.com/en/collections/10663361-commercial-customers) does not train on its commercial products' data by default and deletes API inputs and outputs within 30 days, with exceptions it lists. Read the current terms, and ask about zero retention if you need it.
- Where the client lets you choose the tools, leave out those you do not want answered to a provider, such as `connectors`.

### Set up the client

| Client | How it reaches VajraDB | How it reaches the provider |
|---|---|---|
| Claude Code | [`claude mcp add`](mcp.md#connect-claude-code), from the computer it runs on | An Anthropic API key in `ANTHROPIC_API_KEY`, or a Claude account |
| Claude Desktop | A local server in `claude_desktop_config.json`: [`vajradb-cli mcp`](mcp.md#stdio-clients) | The Claude account signed in to it |
| Codex | `~/.codex/config.toml`, below | An OpenAI key or a ChatGPT account |
| goose, opencode | The files [above](#2-connect-a-client) | Another provider and its key in place of Ollama |

- **Claude Desktop: use the local server, not a "custom connector".** [Anthropic's page](https://support.claude.com/en/articles/11175166) says a custom connector is reached from Anthropic's cloud rather than from your computer, so it is the setup [below](#the-provider-calls-the-server); a server in `claude_desktop_config.json` uses your own network. The same goes for a client's web or cloud version: its tool calls do not start on site.
- **goose** takes the provider and its key from `goose configure`, which keeps the key in the system's keyring. Its `extensions` stay as they are.
- **opencode**: allow the provider in `policies` in place of `ollama`, and no other.

Codex takes a server's address and the name of the variable its token is in ([its documentation](https://learn.chatgpt.com/docs/extend/mcp?surface=cli)):

```toml
[mcp_servers.vajradb]
url = "https://historian.example.com:8650/mcp"
bearer_token_env_var = "VAJRADB_TOKEN"
```

Keep the provider's key and VajraDB's token apart, each where its client reads it, and revoke either alone.

## The provider calls the server

![Only you and VajraDB are on your site; the MCP client, holding the token, and the model are at the provider. Tool calls come in over the internet to VajraDB's /mcp, and tool answers go out](../images/model-provider-calls.svg)

Some APIs and apps take the address of an MCP server and call it from the provider's own computers: [Anthropic's MCP connector](https://platform.claude.com/docs/en/agents-and-tools/mcp-connector), which needs a server publicly exposed over HTTPS, [OpenAI's remote MCP servers](https://developers.openai.com/api/docs/guides/tools-connectors-mcp), and custom connectors in Claude's and ChatGPT's apps.

**We advise against it.** It gives nothing the setup above does not, and it costs:

- the historian must accept connections from the internet, on a network that should have none coming in;
- the provider holds a token to the historian, which reads **every** tag: a `read` token cannot be limited to a prefix, and a prefix on a `write` token limits only what it writes;
- the calls are made out of your sight, and whoever gets hold of the token and the address can make them too.

Both providers also document a tunnel ([OpenAI](https://developers.openai.com/api/docs/guides/secure-mcp-tunnels), [Anthropic](https://platform.claude.com/docs/en/agents-and-tools/mcp-tunnels/overview)): a program on site connects out to the provider and passes its calls in. That needs no open port, but the provider still queries the historian directly, so the rest of the list stands.

If you must do it all the same:

1. **Expose a copy, not the plant's historian.** Run a second VajraDB server outside the plant's network, holding only the tags the provider may see: write them out with [`vajradb-cli export --tag`](cli.md#export) and load them there with [`import`](cli.md#import). This is the only way to limit what is read.
2. Put a reverse proxy in front of it, with a certificate from a public CA, passing on `/mcp` and nothing else, limiting the rate of requests and, where the provider publishes its addresses, accepting only those.
3. Give the server `--tokens` and TLS, and the provider a `read` token used nowhere else. Never a `write` or `admin` one.
4. Have the provider ask before each call if it can (OpenAI's `require_approval`), and watch [who was refused](server.md#6-see-who-was-refused).
5. Revoke the token when the work is done.
