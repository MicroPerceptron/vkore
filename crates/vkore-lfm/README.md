# vkore-lfm (experimental)

LFM3-1.7B running on `virtio-accel`, starting with its Core ML backend. It loads
the published weights, tokenizes, reads a conversation with tools in the model's
own format, and generates text and function calls. `vkore serve --model` serves
it through vKore's local API, which is how the operator agent uses it. It decodes
greedily only, and there is no other backend.

Not for release: it needs Core ML backend changes that are not in a
`virtio-accel` release. `Cargo.toml` pins revision `74a9304` of the branch
`ft/coreml-packed-model-blocks`, which carries them. It is a member of the
workspace, but `vkored` builds it only with `--features lfm`.

On macOS it builds only with the macOS 26 SDK. With an older one, add
`--exclude vkore-lfm` to workspace-wide Cargo commands; the public backend check
does this itself, so the macOS 15 runner does not check this crate.

## Run it

Download `LFM3-1.7B-QAD-Q4_0.gguf` (1,049,615,680 bytes, SHA-256
`43a7d09a0e9cba91b63eb7052488b9564569bddfd65754d2e426465e572a7452`) from
`LiquidAI/LFM3-1.7B-GGUF` on Hugging Face. It is under the LFM Open License v1.0,
which permits commercial use only below 10 million US dollars of annual revenue.
vKore does not ship it. Then, on macOS 26:

```sh
cargo run --release --example chat -- <model.gguf> gpu chat "What is 17 x 24?" 400
```

`ane` instead of `gpu` selects the CPU and Neural Engine policy; `complete`
instead of `chat` continues the text with no conversation around it.

To serve it to the agent or any client of the OpenAI chat protocol:

```sh
cargo run --release -p vkored --features lfm --bin vkore -- serve --model <model.gguf>
```

Loading and warming up take up to a minute; then it serves `lfm3-1.7b` at
`http://127.0.0.1:8080/v1` ([docs/inference.md](../../docs/inference.md)).

## What is here

- `graph`: a convolution block, an attention block (full or sliding, with the key
  and value caches bound as buffers) and the output head, one program each.
- `model`: the blocks in order with their state. Each is loaded for one token and
  for chunks of 64; a short last chunk is padded.
- `load`, `gguf`: a bounded reader and the weight mapping. `Q4_0` projections go
  into the graphs as they are stored; the `Q6_K` embedding, tied to the output
  projection, as 8-bit constants. Nothing is requantized.
- `tokenizer`, `prompt`, `calls`: the model's BPE, its conversation format with
  tools, and the reading of a reply's function calls. Every tag is a token the
  program writes by id; text, including what a tool answered, cannot produce one.
- `session`, `engine`: a model that keeps what it has read between requests that
  continue one conversation, and a thread that owns it and answers one request at
  a time, stoppable between tokens.
- `reference`: the same blocks in plain binary32.

The backend changes admit seven float operators in the tier that keeps weights
packed, store large constants in Core ML's weight file instead of inline, and
keep weights packed when scales are negative or zero.

## Checked

- `cargo test --release` (macOS 26): the runtime (chunks, padding, single steps,
  sliding caches, reset) on a tiny random model against the reference, under all
  three compute policies, within 3% of the largest value for activations and 5%
  for scores; the file reader, block decoding, tokenizer and sampler. The errors
  are identical across policies, so Core ML probably ran the tiny graphs on one
  engine.
- With the real weights, a handful of prompts gave sensible and, where checkable,
  correct answers (17 x 24 = 408), and a request with a tool came back as a
  well-formed call. Neither the activations nor the tokenizer has been compared
  with another implementation of this model.
- Through `vkore serve`, the operator agent's opt-in live test
  (`crates/vkore-agent/tests/live.rs`) drove a pretend machine: the model proposed
  typing `version`, read the console after it was approved, and reported what it
  said, correctly, in 51 s. That is one run. Over HTTP, the first two requests after
  loading took about 14 s each (for 60 and for 10 tokens), the stalls below.
- The prompt follows the model's published template by reading it, not by
  running it: whether the token sequences match another implementation's is not
  checked.

## Measured

Apple M3, 16 GB, on battery, 2026-11-28, real weights, 4096-token context.

| | CPU+GPU | CPU+ANE |
| --- | --- | --- |
| Load | 19 to 25 s | 35 to 36 s |
| Warm-up | about 10 s | about 10 s |
| One token through the blocks, median | 51 ms | 51 ms |
| Generating, between stalls | about 17 tokens/s | about 17 tokens/s |
| Peak memory footprint | 2.8 to 2.9 GB | 2.3 GB |
| Peak resident size | about 6.4 GB | 6.4 to 7.1 GB |

A 64-token chunk took about 170 ms on CPU+GPU between stalls, roughly 370 tokens
a second.

## What stands in the way

0. **Greedy only, one at a time.** There is no sampling (a request that asks for
   it is refused), and a second request waits for the first. The context is 4096
   tokens, shared by the tool list, the history and whatever the agent reads.
1. **Stalls.** The first submission of the chunk programs takes about 6 s and of
   the one-token programs 3 to 4 s; the warm-up pays these. Further stalls of 3
   to 7 s still occur, on the first reply after warm-up and after the machine has
   been idle for 20 s (4.6 s seen once). A reply can therefore start many seconds
   late. Removing the backend's fast-prediction hint made it worse. The cause is
   not established.
2. **Two copies.** Each block is compiled twice, for one token and for 64.
   Core ML functions that share weights might halve that; the backend does not
   use them.
3. **The Neural Engine** policy once printed `ANE model load has failed for
   on-device compiled macho`, so some of it may not run there.
4. **Compiling.** Every launch compiles the programs again.
