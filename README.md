<p align="center">
  <img src="desktop/src-tauri/icons/icon.png" width="120" alt="ruagent" />
</p>

<h1 align="center">ruagent</h1>

<p align="center">A personal multi-backend agent runtime built around <strong>model-driven multi-agent collaboration, self-directed segmented context compression, permanent memory, and dreaming</strong></p>

<p align="center">
  <strong>English</strong> | <a href="README.zh.md">简体中文</a>
</p>

<p align="center">
  <a href="docs/INSTALL.md">Install Guide</a> · <a href="docs/OVERVIEW.en.md">Deep Dive</a> · <a href="#what-i-learned-building-it">What I Learned</a> · <a href="LICENSE">MIT License</a>
</p>

> The name is **Ru**st + **agent** with the `st` dropped. In Chinese it's pronounced **rua gen** (`/rwɑː dʒɛn/`), after **rua**, Chinese internet slang for squishing and ruffling a cat with both hands just because you can. Instead of running in circles around a pile of agent harnesses myself, I'd rather round up every agent already on my machine, give them a good rua, and send them off to work. English speakers can just say **ru agent** (`/ˈruː ˈeɪdʒənt/`).

You bring the requirements, set the direction, and make the final call. The main agent breaks the work down, hands it out, keeps an eye on it, and signs off on it. The coding agents already on your machine do the actual work.

- **Model-driven multi-agent collaboration**: Claude Code, Codex, Pi, Grok, GenericAgent, and Antigravity plug in natively over ACP. The main agent's context stays separate from the execution layer, work is split and cross-reviewed automatically according to what each model is good at, and you can swap the main model at any point in the same session.
- **Self-directed segmented context compression**: The raw conversation is kept on local disk forever, every message numbered. The main agent picks any range that has already wrapped up and compresses it into a structured summary. When it needs to look back, it reads the originals back by number and appends them at the tail, so the cache never gets busted. A separate working state (goal, notes, todos) keeps long tasks from drifting off course.
- **Permanent memory**: Model capability is rented; what your projects accumulate stays yours. Memory is split into global and per-project scopes and keeps building up user rules, design rationale, and lessons learned the hard way. New sessions inherit it automatically.
- **Dreaming**: Kicks off in the background on a schedule or by hand. It fact-checks and tidies up the scratch notes against the commit history, then distills them into an immutable, versioned project knowledge base (a wiki). Live sessions only get a one-line summary appended at the tail, so the cache stays intact.

So far it has only been verified on macOS (Apple Silicon). The main ways to use it are the desktop app and the iPhone remote, and it's still early days.

<p align="center">
  <img src="assets/readme/context-compression-projection.gif" alt="Self-directed segmented context compression: 179k of raw context, only 21k sent this turn" width="720" /><br />
  <sub><em>Self-directed segmented context compression: the model picks ranges that have already wrapped up and compresses them into summary blocks, taking occupancy from 91.7% down to 16.4%. Read-backs are only appended at the tail, so the prefix cache stays intact.</em></sub>
</p>

## Installation (a guide for your AI)

Installation involves wiring up multiple backends, adapters, and patches, so the easiest route is to copy the prompt below into whatever AI coding agent you already use on your machine (Claude Code, Codex, Pi, etc.). It will follow the install guide and stop to ask you whenever there's a call only you can make:

```text
Following https://github.com/Yaoylx/ruagent/blob/main/docs/INSTALL.md, install ruagent on this machine for me. Stop and ask me whenever there's a decision I need to make.
```

- Want to read through the guide first or install by hand? Go straight to [docs/INSTALL.md](docs/INSTALL.md). It's currently written in Chinese only, but your coding agent can follow it as-is.
- For a deep dive into the system architecture, how the six kinds of workers collaborate, segmented compression, permanent memory, dreaming, and a guided tour of the source, see [docs/OVERVIEW.en.md](docs/OVERVIEW.en.md).

## What I learned building it

### 1. Multi-agent is really multi-model collaboration

The author of Pi once wrote that *all the frontier models have been RL-trained up the wazoo, so they inherently understand what a coding agent is.*

Every model vendor runs RL against its own harness. Doesn't it follow that a model performs best inside its own harness?

Then there's no point in me reinventing the wheel with yet another read / edit / bash toolset. However good I am, am I really going to write it better than Codex or Claude?

So every worker in ruagent is plugged in natively: Claude Code, Codex, Pi, Grok, GenericAgent, Antigravity, all through ACP. They keep their own tools, their own loops, and their own models, and I don't change a single line.

Multi-agent interaction is, at heart, multi-model interaction. Models have different strengths, and each job should go to whichever model is strongest at it. That may also be why multi-agent collaboration has been getting so much attention lately.

Right now each vendor's models have their own personality and strengths (what follows is purely my gut feeling as of December 8, 2026, when I wrote this. Models move fast, so this may look different before long):

- GPT: Rigorous, great for backend work and math-heavy logic. A worker you can trust, or for short: the workhorse that actually lets you sleep at night. But it's defensive to a fault, forever hedging, padding every answer with caveats, and burying everything under a pile of CYA disclaimers.

  <img src="assets/readme/gpt-defensive-hedging-meme.jpg" alt="A meme stitched together from GPT-style hedging phrases" width="380" />

- Gemini: Strong at writing, putting things into words, and world knowledge. It talks without the hedging, and chatting with it never gives you heartburn. As for actually getting work done... meh. But it's supremely confident, like that coworker whose work is so-so but who is *amazing* at reporting up to the boss. Well, what do you know: I'm the AI's boss. So I use it as my product manager, keeping me company while I sort out my ideas (read: shoot the shit). Zero heartburn.

  <img src="assets/readme/gemini-flattery-meme.png" alt="A meme of Gemini-style flattery lines" width="380" />

- Claude: Great for divergent thinking and bouncing ideas around. It has its own sense of taste, and every now and then it hands you a happy surprise that scratches exactly the right itch in your brain and works the knots out of your head.

Same goes for harnesses: Pi is minimalist, Claude Code and Codex are full-featured, GenericAgent is built for tasks that ride on your local browser's logged-in sessions...

Take writing SCI-indexed research papers. There's an endless stream of research skills out there, all hoping that the anti-defensive-writing prompts stuffed inside will keep GPT from turning out papers that reek of AI. In practice, pages of anti-defensive-writing prompts don't help, and GPT still drifts toward writing it up like a report. When that happens, stop pushing hard in the wrong direction: use Claude to brainstorm, Codex to run the experiments, Claude to write the first draft, and Gemini, which hallucinates a lot but is strong on world knowledge and text work, to polish the academic and technical wording and the flow of the argument.

Code is no different. When the same model writes and reviews its own work, the blind spots overlap.

Here's what my day-to-day workflow looks like now:

```mermaid
flowchart LR
  Me[Me, the client] -->|pitches ideas| PM[ruagent main agent]
  PM -->|bounces ideas| C1[Claude]
  PM -->|bounces ideas| X1[Codex]
  PM -->|big task gets a plan first| C2[Claude]
  C2 -->|plan| X2[Codex nitpicks it against the source]
  X2 -->|plan approved| P[Pi writes the code]
  P -->|code| X3[Codex reviews the code and real behavior]
  X3 -->|verdict| PM
  PM -->|delivers results| Me
```

1. I start by talking ideas through with the main agent. The main agent runs on gemini-4-neon, mostly because it talks like a human. I throw out ideas, and its job is to turn my fuzzy thinking into something clear and to spell out the value along the way.
2. Once things start taking shape, I have the main agent pull in Claude (opus5.5) and Codex (gpt-6.2-astra) for a round of discussion each, to see if any good ideas shake out.
3. Big tasks get a plan written into a plan file first, and nothing gets built until it's reviewed: the main agent sends Claude to write the plan, then sends Codex to pick it apart against the source, round after round until I'm happy (note: a human reviewing the plan is the single most important step in the whole process).
4. Once the plan passes, Pi (devin/swe-2-1) is sent off to write the code. While the worker is running, I switch the main agent to gpt-6.2-astra, because the main agent also reviews what the worker does.
5. Before final delivery, Codex does one more pass: is the code actually right, and does what it really does match what the doc set out to do?

Through the whole thing, I do exactly one thing: make wishes. The human is completely out of the micromanagement business.

---

### 2. Context is all you need

Everything is context. No matter which harness you use, how many built-in tools it ships with, or how fancy the UI is, at heart they're all doing the same thing: before the next request goes out, assemble the context the model will find most "useful" to reason over, in the hope of getting a good output.

**Context isolation**: In ruagent, this means the main agent's context is kept apart from the workers'. In real life, a manager's time and energy naturally don't get wasted on implementation details. By the same logic, the context of the main agent, the one thinking, supervising, and assigning work, should naturally be separate from the context of the workers doing the work.

ruagent has 13 tools in total right now, and I deliberately didn't write any execution-layer tools. A worker might make hundreds of tool calls and search, read, and write who knows how many files in its own session, but all that comes back into the main agent's context is one concise delivery. The main agent and the workers each hold their own context. Every session and every worker task also has a complete event log, addressable by number down to the individual entry, so when details need checking, the main agent can search and read the deliveries and the workers' work records directly.

Also, I think having an expensive model loop through read, edit, and the rest of the execution-layer tools from start to finish is a waste. Caching helps, but it's still pricey.

I used to have an expensive model do everything end to end. Now opus5.5 only gets to talk ideas and review plans. Pi runs devin/swe-2-1 (Cognition's post-train of kimi k3) and grinds through the tool loop round after round, building and testing against the doc. Codex runs gpt-6.2-astra to check whether the code is written correctly and whether it actually behaves the way the doc intended. Since swe is currently free to call as a worker, my daily AI spend has dropped a lot.

Personally, I think that as long as there's a plan doc, a cheap model like flash working as the worker with GPT supervising is genuinely good enough for most jobs. Everyone knows how defensive GPT is, but that's exactly the point: swe2.1 isn't cut out for open-ended, divergent work, so you need GPT to go over the doc with a fine-tooth comb and nitpick every corner. Two personality flaws that fit together perfectly, honestly a match made in heaven. Case in point: over the better part of this past month, ruagent's own thirty-odd commits and tens of thousands of lines of code were all written by swe2.1 under gpt-6.2-astra's supervision.

<p align="center">
  <img src="assets/readme/token-usage-stats-dashboard.png" alt="ruagent token usage stats: swe-2-1 handles the vast majority of execution-layer calls" width="780" /><br />
  <sub>ruagent token usage stats: swe-2-1 handles the vast majority of execution-layer calls</sub>
</p>

**Context offloading**: In ruagent, this means the arbitrary-range segmented compression algorithm. (It was inspired by [ranxianglei/billion-context](https://github.com/ranxianglei/billion-context). When the project first came out, its author posted a video about it on Bilibili. I already happened to follow that creator, so it landed on my home feed right away. I have to say, it's a stroke of genius. All told, it took me about a month of learning as I went to finish the first version of my segmented compression algorithm.)

Put simply: raw messages live on disk permanently, each with a unique ID like m00007. To compress, the model picks a start_ref and an end_ref on its own, say m00011 through m00099, and uses the `compress_context` tool to replace that stretch of original messages with a summary of the range. The only thing that changes is the context sent to the LLM on the next turn. The original message history is offloaded to disk and can be searched and read back at any time, so nothing is ever lost.

<p align="center">
  <img src="assets/readme/context-compression-desktop-ui.png" alt="Segmented context compression visualized in the desktop app: how raw messages, compressed blocks, and summaries map onto each other" width="800" /><br />
  <sub>Segmented context compression visualized in the desktop app: how raw messages, compressed blocks, and summaries map onto each other</sub>
</p>

The usual approach to compression today is that once you hit a hard threshold you've set, say 85%, it kicks in automatically and bundles the earlier context into a summary. Some setups also let you decide what fraction at the end stays out of compression, and so on. It's all in service of better compression and losing as little information as possible. But I don't think a percentage should decide when to compress, and you shouldn't be limited to cutting from the beginning either. Any stretch that has already wrapped up, and earns very little by staying in context, should be the model's own call to compress or not. Also, compression summaries usually care about what happened in the past, while genuinely useful compression cares about "what the past has led me to believe now". The summary spells things out in a fixed structure: which facts currently hold, how far verification has gotten, which decisions are still in force and why, which user requirements still apply (with citations), and anchors for looking things up later. The user's own words are first-class citizens.

As for what to do next, I don't think it belongs in the compression summary. Development moves linearly forward, and for the cache's sake we never touch earlier context, so a "next step" written into an old summary goes stale fast and may even contradict what comes later. So ruagent calls the `working_state_update` tool itself to maintain a small working state holding just three things, goal, note, and todo, updated as it goes. That way long tasks don't drift off course as compression piles up.

At first I also wrote a decompression function, but I never wired it in. Thinking it over, decompressing just isn't worth much. Undoing a compressed block and then compressing again risks blowing out the current context, and more to the point, if a stretch of history has already been compressed, that means it contributes very little to the work at hand. When you really need to revisit an old detail, searching the original by number and reading it back into context is plenty. What gets read back is just an ordinary tool result, it can be compressed again later, and it doesn't bust the cache by changing earlier context.

Development moves linearly forward, and so does time. So every time ruagent sends a request, it prefixes each real user message with a timestamp, like `〔2026-12-07 Mon 13:14〕`. It costs a few extra tokens, but the model can tell what was decided yesterday and what was changed just now. Personally, I think that's worth it.

---

### 3. Model capability is rented; the memory structure is yours

Today Fable is crowned the new king; tomorrow some goo-goo-ga-ga dark horse stages its own *Return of the Dragon King* (the classic Chinese web-novel twist where the underdog storms back to claim the throne). The model vendors have always taken turns on the throne: one wraps up its number and the next is already strutting on stage. But whoever wears the crown, model capability is ultimately rented. And whatever harness you use, everything a project accumulates along the way, from the things you've said to the rules you've set to the potholes you've hit during development, belongs in a memory structure you hold in your own hands.

So ruagent maintains its own internal message structure (text, tool calls, tool results, compression summaries, and each vendor's native reasoning data) and only assembles it into the Responses or Anthropic request format right before a request goes out. (Don't ask me why there's no Google format. Back then Gemini was still "America's Doubao", the American answer to ByteDance's mass-market chatbot, so derpy it was drooling all over itself and nowhere near standing on its own two feet. Besides, magpie can translate between formats anyway, and using a different model doesn't have to mean using a different request protocol, even if you lose the native reasoning blocks.) Within the same ruagent session, you can chat with gemini this turn, switch to opus the next, and switch to gpt-6.2-astra before the workers start so it can supervise and review the development. However you switch, it's the same context.

The memory system is split into global and per-project. A project folder is your workspace, and each project maintains its own memory. While working, the main agent calls the memory_write tool on its own to jot down memories. My earlier memory module had five layers: rules, lessons, facts, procedures, and proposals. Later I found that GPT loves to write down the entire development history of a single topic, one entry for every point in time.

<p align="center">
  <img src="assets/readme/memory-append-duplication.png" alt="In the old memory system, the same topic kept getting appended to, with obsolete entries struck through" width="480" /><br />
  <sub>In the old memory system, the same topic kept getting appended to, with obsolete entries struck through</sub>
</p>

Models tend to append to memory rather than update its state, so memories from different features across different sessions got messier and messier. So not long ago I introduced scratch notes (note), the memory wiki, and dreaming. The main agent now only jots down whatever it thinks matters (design thinking, decision rationale, pitfalls it hit, and so on), and leaves the tidying up of memory to dreaming in the background.

<p align="center">
  <img src="assets/readme/session-and-memory-panel.png" alt="The desktop session and memory panel: rules, lessons, and scratch notes" width="800" /><br />
  <sub>The desktop session and memory panel: rules, lessons, and scratch notes</sub>
</p>

Dreaming can be triggered passively or actively. When it runs, it checks the scratch notes against the project's code changes and distills them into an immutable, versioned wiki release.

<p align="center">
  <img src="assets/readme/dreaming-config-panel.png" alt="The dreaming settings panel: automatic policy, manual trigger, and run status" width="700" /><br />
  <sub>The dreaming settings panel: automatic policy, manual trigger, and run status</sub>
</p>

When dreaming publishes a new wiki, it simply appends a one-line summary to the tail of each running session instead of refreshing the memory snapshot and busting the cache.

<p align="center">
  <img src="assets/readme/dreaming-wiki-publish-notice.png" alt="The one-line summary appended to the tail of a session after a wiki is published" width="640" /><br />
  <sub>The one-line summary appended to the tail of a session after a wiki is published</sub>
</p>

With project memory and dreaming in place, every new session starts out with the latest wiki index and all the user rules, so everything the project has accumulated is right there. That's why I'd recommend switching sessions often. Take a long development task in one specific area: even with the earlier work fully compressed into summaries, it may well be nothing but noise for the next feature. These days I tend to open a new session for each new feature. Once we've talked it through and the plan doc is locked in, I fork straight into an isolated branch and let GPT run it with swe2.1 in tow. Until the final commit lands, I barely glance at what's going on in there. If GPT has reviewed it against the plan doc and says pass, I merge it straight into main.

---

### 4. Work is work, learning is learning

In the AI era, learning is learning and work is work. In half a day, AI can crank out more work than I could ever review. The nice thing about this compression algorithm and memory system is that your entire process gets recorded intact. Once the work is done, you can just tell the AI what you want to learn and have it distill its own work for you. Less is more: internalize it as your own knowledge and keep learning and growing.

It got me thinking: your boss never touched the actual development of your project either, yet still holds forth to the big boss in meetings like an old hand. Isn't that just distilling your work?

Same with me. I'm the AI's boss. When a feature is about done, I have the AI distill that stretch of work and walk me through it. I don't care what the AI actually did, since the original words, memories, decisions, deliveries, and events are all kept intact locally anyway. Once the AI has finished the job, I learn whichever part I want, ask the AI about anything I don't get, and then I'm ready to give my report.

Besides distilling, you also need retrospectives. After a long task finishes, have the AI dig through the past sessions itself and work out which mistakes kept recurring in this round of development, which tools were a pain to use, and which modules are due for a refactor. Because my own original words are all still there, the AI's suggestions don't easily drift from what I wanted in the first place. When you write design docs day to day, it's easy to end up theorizing from an armchair and chasing ideals: some designs look great on paper and simply don't work once they're really running. That's when a fully preserved record of real usage pays off. Refactoring has to come from pitfalls you've actually hit and pain you've actually felt. Otherwise it's duckweed with no roots, drifting wherever the current goes.

<p align="center">
  <img src="assets/readme/cross-review-retrospective.png" alt="One retrospective distillation: no-holds-barred reviews of all 13 current tools, plus the core disagreements from a cross-debate with Claude and Codex" width="800" /><br />
  <sub>One retrospective distillation: no-holds-barred reviews of all 13 current tools, plus the core disagreements from a cross-debate with Claude and Codex</sub>
</p>

---

### Wrapping up

Looking back at that whole list (main/worker isolation, cross-protocol assembly from my own format, self-directed range compression, timestamps, notes, the memory wiki, dreaming, multi-model cross-review, switching sessions often, refactoring often), none of it is anything special on its own. But after kneading all of it into one system and using it myself every day, I've found I need to step in less and less, and my wishes come true better and better. Base models keep getting stronger, and a lot of things should be handed back to the model itself: the multi-agent orchestration layer, the context layer, the prompt layer, and so on. My feeling right now is that as long as the plan doc is solid, you can fork the rest off into isolation and let it free-range. It's all thrashing around in a branch anyway, so you just show up at delivery time to harvest the crop.

For now it's mainly me using it day to day on my Mac. It started out as a TUI, but once I built the Tauri desktop app, the TUI was more or less abandoned. ruagent has kept iterating on the TUI on its own, but honestly, what it has iterated its way to is still a hot mess. I basically only use the desktop and phone apps.

<table>
  <tr>
    <td align="center" width="50%">
      <img src="assets/readme/mobile-chat-session.png" alt="Phone chat screen: delegating research and a design-doc draft to Claude" width="300" /><br />
      <sub>Phone chat screen: delegating research and a design-doc draft to Claude</sub>
    </td>
    <td align="center" width="50%">
      <img src="assets/readme/mobile-context-todos.png" alt="Phone context and todo screen" width="300" /><br />
      <sub>Phone context and todo screen</sub>
    </td>
  </tr>
</table>

Then there are the workers. When I first started, grok4.6 and the Grok CLI had just come out of nowhere, and I thought the Grok CLI was pretty well made, so Grok was the first one I wired in. Once Pi was hooked up, I basically stopped writing code by hand. The harnesses wired in now are all ones I use myself, each with its own strengths. The ones that aren't in, like dsh, are missing simply because I've never used them. If you need one, have your AI wire it in. It's easy.

ruagent is still in early development, and there are surely bugs I haven't found yet. I'm just one person, and my knowledge, experience, and tokens only go so far. Consider this a rough first offering tossed out to get the conversation going, in the hope that it draws out better ideas than mine. I'd love to hear from you and compare notes.

## References and Acknowledgments

**Design and UI references**

- [ranxianglei/billion-context](https://github.com/ranxianglei/billion-context) — Inspiration for the arbitrary-range segmented context compression algorithm
- [stackedlol/ascii-sharks](https://github.com/stackedlol/ascii-sharks) — The shark animation in the UI (vendored under the MIT License in `desktop/src/vendor/ascii-sharks/`)
- [vastsa/PI-Desktop](https://github.com/vastsa/PI-Desktop) — Desktop UI reference
- [karpathy / LLM Wiki Gist](https://gist.github.com/karpathy/442a6bf555914893e9891c11519de94f) — Reference for the wiki idea

**ACP protocol, backend adapters, and upstreams**

- [agentclientprotocol/agent-client-protocol](https://github.com/agentclientprotocol/agent-client-protocol) — The Agent Client Protocol (ACP) specification
- [agentclientprotocol/claude-agent-acp](https://github.com/agentclientprotocol/claude-agent-acp) — ACP adapter for Claude Code
- [agentclientprotocol/codex-acp](https://github.com/agentclientprotocol/codex-acp) — ACP adapter for Codex
- [svkozak/pi-acp](https://github.com/svkozak/pi-acp) — Upstream ACP adapter for Pi
- [lsdefine/GenericAgent](https://github.com/lsdefine/GenericAgent) — Upstream for the GenericAgent browser worker

**Community thanks**

- [linux.do](https://linux.do) (a.k.a. "L站", a new ai tech community) — Where I've learned a ton

## License

This project is open-sourced under the [MIT License](LICENSE).
