<p align="center">
  <img src="desktop/src-tauri/icons/icon.png" width="120" alt="ruagent" />
</p>

<h1 align="center">ruagent</h1>

<p align="center">围绕<strong>多 agent 协作自主编排、context 自主分段压缩、永久记忆、做梦</strong>构建的个人多后端 agent 运行时</p>

<p align="center">
  <a href="README.md">English</a> | <strong>简体中文</strong>
</p>

<p align="center">
  <a href="docs/INSTALL.md">安装手册</a> · <a href="docs/OVERVIEW.md">详细介绍</a> · <a href="#个人开发体会">个人开发体会</a> · <a href="LICENSE">MIT License</a>
</p>

> 拼法是 **Ru**st + **agent**（去掉 `st`），中文念 **rua gen**（`/rwɑː dʒɛn/`），取的就是“rua 猫”那个 **rua**——与其自己围着一堆 agent harness 打转，不如把本机各家 agent 凑在一起随手 rua、派出去干活；英文直接念 **ru agent**（`/ˈruː ˈeɪdʒənt/`）就好。

你只负责提需求、定方向和拍板，主 agent 负责拆解、派活、监督和验收，本机已有的各家 coding agent 负责实际执行。

- **多 agent 协作自主编排**：原生通过 ACP 接入 Claude Code、Codex、Pi、Grok、GenericAgent、Antigravity，主 agent 与执行层上下文分离，按模型长处自动分工与交叉审查，同一会话可随时切换主模型。
- **context 自主分段压缩**：原始对话按编号永久保存在本地，主 agent 自主挑选已经收束的任意区间压成结构化摘要，需要回看时按编号读回并追加在尾部不打穿缓存，配合独立工作状态（目标、笔记、待办）防止长任务跑偏。
- **永久记忆**：模型能力是租来的，项目积累留在自己手里；记忆按全局与项目分治，持续沉淀用户规则、设计理由和踩坑记录，新会话自动继承。
- **做梦（Dreaming）**：后台按策略或手动触发，结合代码提交记录核查并整理随手记，蒸馏发布不可变版本的项目知识百科（wiki），仅在活跃会话末尾追加一句话摘要、不打穿缓存。

当前已验证平台为 macOS（Apple Silicon），主力形态是桌面端与 iPhone 远端，目前处于早期开发阶段。

<p align="center">
  <img src="assets/readme/context-compression-projection.gif" alt="上下文自主分段压缩：原文 179k，这一轮只发 21k" width="720" /><br />
  <sub><em>上下文自主分段压缩：模型自主挑选已收束的区间压成摘要块，占用从 91.7% 降到 16.4%，读回只追加在尾部、不打穿前缀缓存。</em></sub>
</p>

## 安装（给 AI 的安装指南）

安装涉及多后端接入、适配器与补丁，建议直接把下面这段提示词复制给你电脑上正在用的 AI coding agent（Claude Code、Codex、Pi 等），让它按安装手册执行，并在需要你拍板的地方停下来问你：

```text
根据「https://github.com/Yaoylx/ruagent/blob/main/docs/INSTALL.md」，给我在本机安装 ruagent，需要我决策的停下来告诉我。
```

- 想先通读手册或手动安装，直接看 [docs/INSTALL.md](docs/INSTALL.md)。
- 想深入了解系统架构、六种 worker 协作、分段压缩、永久记忆、做梦机制与源码导航，直接看 [docs/OVERVIEW.md](docs/OVERVIEW.md)。

## 个人开发体会

### 一、多 agent 的本质是多模型协作

Pi 的作者发过一篇文章，里面提到，*all the frontier models have been RL-trained up the wazoo, so they inherently understand what a coding agent is.*

模型厂商都针对自家的harness做RL，是否可得模型在自家的harness上表现最好？

那我再自己写一套 read / edit / bash 重复造轮子没啥意义，再会写能有codex/claude写得好？

所以 ruagent 里的worker全是原生接入：Claude Code、Codex、Pi、Grok、GenericAgent、Antigravity，统一走 ACP 接进来。它们继续用自己的工具、自己的循环，自己的模型，我一行不改。

多 agent 交互，本质上是多模型交互。模型能力侧重点不一样，对应工作应选对应能力最强的那个，这也可能是为什么最近大家对多agent协作的关注度变高的原因。

目前模型性格和长处各家不一样（以下纯属 2026 年 12 月 8 号写当前文档这个时间点的个人体感，模型更新迭代快，过段时间可能就不一样了）：

- GPT：严谨，适合后端和数理逻辑，是一个可信任的工作者，简称干活让人踏实的牛马，但过度防御，动不动反复叠甲、写一大堆免责啰嗦。

  <img src="assets/readme/gpt-defensive-hedging-meme.jpg" alt="GPT 式叠甲措辞拼成的梗图" width="380" />

- Gemini：文书、表达和世界知识强，说话不叠甲，聊起来不烧心。干活能力嘛，一般，但究极自信——像公司里活干得一般、但特别会给领导汇报的角色。巧了，我就是 AI 的领导，拿它当产品经理陪我理想法（吹牛逼），不烧心。

  <img src="assets/readme/gemini-flattery-meme.png" alt="Gemini 式吹捧话术梗图" width="380" />

- Claude：适合发散、适合灵感碰撞，有自己的审美，时不时能给你意外之喜，抚平你大脑的褶皱。

不同的harness也是，pi简约，Claude code、codex完善，generic agent针对本地浏览器登录态任务......

拿写sci论文举例，市面上层出不穷的科研skills，指望能靠着skills里面的反防御性写作提示词来规避gpt写出的ai味sci论文，但实际上靠大段的反防御性写作的提示词没用，gpt还是会偏向于写成报告的形式，这种情况就不要在错误的方向上使劲了，Claude拿来发散思路，codex拿来跑实验，Claude写初稿，Gemini幻觉大但是世界知识和文本工作强，那就挑学术、专业用词，行文逻辑来润色。

写代码也一样，同一个模型自己写、自己审，盲区是重合的。

我现在的日常工作流是这样的：

```mermaid
flowchart LR
  我[甲方：我] -->|提想法| PM[ruagent 主 agent]
  PM -->|拉来碰撞| C1[Claude]
  PM -->|拉来碰撞| X1[Codex]
  PM -->|大任务先出方案| C2[Claude]
  C2 -->|方案| X2[Codex 对照源码挑刺]
  X2 -->|方案通过| P[Pi 写实现]
  P -->|代码| X3[Codex 审代码和实际效果]
  X3 -->|验收结论| PM
  PM -->|交付结果| 我
```

1. 我先跟主 agent 聊想法。主agent模型gemini-4-neon，主要是说人话，我说想法，负责把我模糊的想法理清楚，顺带提供清晰价值
2. 聊出点眉目后，让主 agent 拉着 Claude（opus5.5） 和 Codex（gpt-6.2-astra） 各讨论一轮，看看有没有好点子
3. 大任务先出规划写进计划文件，审过再动手：主 agent 派 Claude 写方案，再派 Codex 拿着方案对照源码挑刺，反复改到我满意（注意人工审核方案这是全流程里最重要的一步）
4. 方案过关，派 Pi (devin/swe-2-1)去把代码写出来，worker在跑的这段时间我会把主agent切成gpt-6.2-astra，因为主agent也会审worker干的活
5. 最后交付前再让 Codex 核一遍：代码到底写没写对，跑出来的实际效果和文档里想做的是不是一回事。

全程我只干一件事：许愿。人彻底退出微观调度。

---

### 二、Context is all you need

一切皆 context，不管你是什么 harness、内置了多少工具、界面多花哨，本质上都在干同一件事——在下一次请求发出去之前，更好的组装对模型来说更“有效”的context去推理，以期达到一个好的output。

**上下文隔离**：在ruagent里指主从context分离，现实里管理者的时间精力天然不会被具体实现细节浪费，同理，思考、监督、安排工作的主agent的context天然就应该和干活的worker 的context分开。

ruagent现在一共13个工具，我是故意没写执行层的工具，worker在自己会话里跑几百次工具调用、搜读写n份文件，回到主 agent 上下文里面的只是一份精炼交付，主从各自持有自己的context，每个会话、每次 worker 任务也都有完整的事件日志，能按编号定位到具体哪一条，需要核查细节的时候主agent也能直接去搜、读交付和worker的工作记录。

还有就是我觉得全程拿贵的模型去循环 read、edit 这些执行层工具很浪费，虽然有缓存，但还是贵。

以前拿贵模型一条龙，现在 opus5.5只拿来聊想法、审计划，pi接的devin/swe-2-1（Cognition拿kimi k3后训练的），一轮轮去按照文档开发、测试跑工具循环，codex接的gpt-6.2-astra用来审核代码是否写对，代码的实际效果是否和文档想要的实现一致，由于目前swe作为worker层是免费调用，现在我每天在ai上的花费也降低了很多。

我个人觉得在有计划文档的情况下，大部分便宜模型如flash作为worker，gpt监督干活是真的够用了，众所周知gpt的防御性，但正好，swe2.1不适合做发散性的任务，就得gpt面面俱到按照文档去挑刺，高山流水遇知音了属于是，例子就是ruagent自身这大半个月以来三十几个commit几万行代码都是swe2.1在gpt-6.2-astra的监督下写的。

<p align="center">
  <img src="assets/readme/token-usage-stats-dashboard.png" alt="ruagent 的 token 用量统计：swe-2-1 承担了绝大部分执行层调用" width="780" /><br />
  <sub>ruagent 的 token 用量统计：swe-2-1 承担了绝大部分执行层调用</sub>
</p>

**上下文卸载**：在ruagent里面指任意分段压缩算法，（灵感来源于[ranxianglei/billion-context](https://github.com/ranxianglei/billion-context)，这个项目刚出的时候他的作者就在b站上发视频推广了，正好我之前有关注这个up，所以第一时间就在首页刷到了，不得不说这是个天才的想法，我前前后后花了差不多一个月才边学边写完第一版分段压缩算法）。

简单来说，就是原始消息以唯一编号类似m00007一直存在于硬盘，压缩通过模型自主选择确定的start_ref、end_ref比如从m00011~m00099，借助`compress_context`工具，直接拿这个区间的摘要去替换这部分原文，改变的部分只是下一轮发给LLM侧的上下文，原始的消息历史就卸载到了硬盘，并且可以随时搜索读取之前的历史，达到永久不丢信息的效果。

<p align="center">
  <img src="assets/readme/context-compression-desktop-ui.png" alt="桌面端的上下文分段压缩可视化：原始消息、压缩块与摘要的投影关系" width="800" /><br />
  <sub>桌面端的上下文分段压缩可视化：原始消息、压缩块与摘要的投影关系</sub>
</p>

目前常见的压缩是达到你设定的硬阈值后，比如85%，就开始自动压缩，把前面的context打包总结，还有可以设定后面有多少比例不进入压缩范围等等，都是为了更好的压缩效果，尽可能的少丢信息，但我觉得什么时候压缩，不应该由百分比决定，也不该只能从头开始切，只要是一段已经收束、继续留在context里面收益很低的区间，都应该由模型自己决定要不要压缩，而且压缩的摘要往往关心过去发生了什么，真正有用的压缩关心的是“过去发生的事情使我现在相信什么”，摘要按固定结构写清楚：现在哪些事实成立、验证到了哪一步、仍然有效的决定和理由、仍然生效的用户要求（带引用）、以后回查用的锚点，用户原话是一等公民。

下一步做什么，我觉得不应该混在压缩摘要里面，主要是开发过程是线性递增的，为了缓存我们不会去改前序context，历史摘要里面写的下一步易过时，还有可能前后打架，所以ruagent 自己调用工具`working_state_update`维护一小块工作状态，只放goal、note、todo三样，随时更新，这样长任务就不会随着压缩跑偏。

最开始我也写了解压缩函数，但是我一直没接进去用，因为我想了下，解压缩这件事儿收益很低，把某个压缩块取消，然后再压缩，不仅仅有挤爆当前上下文的风险，更因为一段历史既然已经被压缩了，那就说明它对眼下工作的贡献率很低，真需要回看某个旧细节，直接按编号搜原文读回context就够了，读回来只是普通工具结果，以后照样能再压，而且还不会因为context变动打穿缓存。

开发是线性递增的过程，时间也是，所以 ruagent 每次发请求，都会在每条真实用户消息前面加上时间标记，比如 `〔2026-12-07 周一 13:14〕`，多花几个 token，模型就能看到哪个是昨天定的、哪个是刚才改的，我个人认为是值得的。

---

### 三、模型能力是租来的，记忆结构才是自己的

今天fable新王登基，明天咕咕嘎嘎龙王归来，大模型厂商向来是皇帝轮流坐，你方唱罢我登场，不管谁登基，模型能力说到底是租来的，不管你用什么harness，一个项目跑下来的积累，不论是你说过的话，定过的规矩，还是开发过程中踩的坑，这套记忆结构应该握在你自己手中。

所以，ruagent自己维护了一套内部消息结构（文本、工具调用、工具结果、压缩摘要，各家的原生推理数据），发请求前再拼成responses和anthropic的请求格式（别问我为什么没有谷歌的格式，因为当时gemini还是美国大豆包，糖得流口水，还没有站起来，而且magpie都能转，用不同的模型不一定非要用不同的请求协议，虽然会丢原生推理块），同一个ruagent的会话，这一轮跟 gemini 聊，下一轮切 opus，worker 开工前切成 gpt-6.2-astra 去监督审查开发过程，怎么切都是同一份上下文。

记忆系统分为全局和项目，项目文件夹就是你的工作区域，每个项目维护自己的记忆，主agent在工作途中会自发的调用memory_write工具去写一下记忆，之前的记忆模块我分了五层，分别是规则、经验、事实、流程、提案，后面我发现gpt会喜欢把同一件事不同时间段的开发过程全写上。

<p align="center">
  <img src="assets/readme/memory-append-duplication.png" alt="旧记忆系统里同一主题被反复追加、旧条目废弃划线" width="480" /><br />
  <sub>旧记忆系统里同一主题被反复追加、旧条目废弃划线</sub>
</p>

模型的倾向是追加记忆而不是更新记忆状态，不同session的不同功能的记忆越写越乱，所以前不久我引入了随手记（note）、记忆wiki和做梦，主agent现在只负责随手记一些它觉得重要的东西（比如设计思路，决策理由，踩过的坑等等），整理记忆这些交给后台的做梦。

<p align="center">
  <img src="assets/readme/session-and-memory-panel.png" alt="桌面端会话与记忆面板：规则、经验与随手记" width="800" /><br />
  <sub>桌面端会话与记忆面板：规则、经验与随手记</sub>
</p>

dreaming可被动、主动触发，触发时会把随手记和项目代码变动一起核查一遍，蒸馏成不可变版本的 wiki 发布。

<p align="center">
  <img src="assets/readme/dreaming-config-panel.png" alt="做梦配置面板：自动策略、手动触发与运行状态" width="700" /><br />
  <sub>做梦配置面板：自动策略、手动触发与运行状态</sub>
</p>

dreaming发布新wiki时直接给正在跑的会话尾部追加一条一句话的摘要，不更新memory快照打穿缓存。

<p align="center">
  <img src="assets/readme/dreaming-wiki-publish-notice.png" alt="wiki 发布后在会话尾部追加的一句话摘要" width="640" /><br />
  <sub>wiki 发布后在会话尾部追加的一句话摘要</sub>
</p>

有了项目记忆和dreaming，每个新会话开场都会拿到最新的wiki目录和全部用户规则，项目积累都在，所以我更推荐勤换会话，比如一个特定领域的长任务开发，即使前面开发过程全压成摘要，对下一个功能来说未必不是噪音。我现在更习惯新功能开新会话，聊完后计划文档敲定了就直接分叉到隔离分支让gpt带着swe2.1跑，直到最终提交完我基本不会再看一眼里面发生了什么，gpt对照计划文档审核都说pass了，那我直接就合入主分支。

---

### 四、工作是工作，学习是学习

ai 时代学习是学习，工作是工作，ai半天就能干完一堆我根本review不完的活，这套压缩算法和记忆系统的好处在于，你的全过程都被完好的记录，你大可以完成工作后直接告诉 ai 你要学什么，蒸馏一下ai的工作，less is more，内化成自己的知识，持续学习进步。

我不禁想到，你的领导也没参与你项目的实际开发，开会照样给大领导侃侃而谈，这不就是蒸馏了你的工作吗？

就像我一样，我是ai的领导， 一个需求开发的差不多的时候，我会让ai把这段工作过程蒸馏一遍讲给我听，我也不管ai实际做了啥，反正原话、记忆、决策、交付、事件都完整的留在本地，ai把活干完了想学哪块就学哪块，遇到我不懂的就问ai，然后我就能汇报了。

除了蒸馏，还要复盘。长任务跑完，让 ai 自己翻历史sessions，梳理这轮开发里老犯哪些错、哪些工具不好用，评估哪些模块该重构，因为我本人的原话都还在，ai给的建议也不容易偏离我最初想要的东西。平时写方案设计文档的时候，容易纸上谈兵，陷入理想主义，有些看起来很好的设计，真实跑起来根本不work，这个时候完整留存的真实使用经历就派上用场了，重构的来源一定是真实踩过的坑和痛点，否则便如无根之萍。

<p align="center">
  <img src="assets/readme/cross-review-retrospective.png" alt="一次复盘蒸馏：全部 13 个现有工具锐评，以及与 Claude、Codex 交叉辩论的核心分歧" width="800" /><br />
  <sub>一次复盘蒸馏：全部 13 个现有工具锐评，以及与 Claude、Codex 交叉辩论的核心分歧</sub>
</p>

---

### 最后

回头看上面这一串：主从隔离、自有格式跨协议组装、自主区间压缩、时间、note、记忆wiki、dreaming、多模型交叉审查、勤换会话、多重构——单独拎哪一条出来都很普通，但把它们揉进同一套东西里自己天天用之后，我发现需要我介入的时候越来越少，许愿出来的效果越来越好了。现在基模越来越强，许多东西都应该交还给模型本身，比如多agent编排层，上下文层，prompt层等等，我现在的体感就是只要计划文档写好了，剩下的就分叉隔离出去放养，反正是在分支里面折腾，只等最后交付的时候收菜就好了。

目前主要是我自己在Mac上日常使用，最开始是tui，后面做了tauri桌面端后tui相当于弃用了，虽然ruagent自己也迭代了tui，但是我还是觉得现在迭代出来的tui是一坨，我自己是基本上只用桌面端和手机端。

<table>
  <tr>
    <td align="center" width="50%">
      <img src="assets/readme/mobile-chat-session.png" alt="手机端聊天页：委派 Claude 调研并起草设计文档" width="300" /><br />
      <sub>手机端聊天页：委派 Claude 调研并起草设计文档</sub>
    </td>
    <td align="center" width="50%">
      <img src="assets/readme/mobile-context-todos.png" alt="手机端上下文与待办页" width="300" /><br />
      <sub>手机端上下文与待办页</sub>
    </td>
  </tr>
</table>

再就是各大worker，最开始做的时候，正值grok4.6和grok cli异军突起，我当时是觉得grok的cli做的不错，所以我第一个接的是grok，等接了pi之后，我基本就没有手写过了。现在接的这些harness都是我平常自己用的，各有各的优点，没接进来的比如dsh是因为我自己没用过，有需要可以让ai自己接一下，很简单。

ruagent目前还处于初期开发阶段，还存在一些我没发现的bug，我一个人的力量，见识、经验、token终究有限，抛砖引玉，希望大家多多交流。

## 参考与致谢

**设计与界面参考**

- [ranxianglei/billion-context](https://github.com/ranxianglei/billion-context) — 上下文任意分段压缩算法灵感来源
- [stackedlol/ascii-sharks](https://github.com/stackedlol/ascii-sharks) — 界面鲨鱼动画（仓库内按 MIT 协议引入于 `desktop/src/vendor/ascii-sharks/`）
- [vastsa/PI-Desktop](https://github.com/vastsa/PI-Desktop) — 桌面端界面参考
- [karpathy / LLM Wiki Gist](https://gist.github.com/karpathy/442a6bf555914893e9891c11519de94f) — wiki思路参考

**ACP 协议与各家后端适配器 / 上游**

- [agentclientprotocol/agent-client-protocol](https://github.com/agentclientprotocol/agent-client-protocol) — Agent Client Protocol（ACP）协议规范
- [agentclientprotocol/claude-agent-acp](https://github.com/agentclientprotocol/claude-agent-acp) — Claude Code 的 ACP 适配器
- [agentclientprotocol/codex-acp](https://github.com/agentclientprotocol/codex-acp) — Codex 的 ACP 适配器
- [svkozak/pi-acp](https://github.com/svkozak/pi-acp) — Pi 的 ACP 适配器上游
- [lsdefine/GenericAgent](https://github.com/lsdefine/GenericAgent) — GenericAgent 浏览器 worker 上游

**社区致谢**

- [L站（linux.do）](https://linux.do) — 学到很多知识

## License

本项目基于 [MIT License](LICENSE) 开源。
