# EVIDENCE — 微信通道：入站图片、出站附件、引用消息与发送恢复

日期：2026-11-26。基线：`af20ddd8`（隔离 worktree）。
只读研究 + 单元级实测；**没有**对真实 iLink/微信发请求，没有读写 live 数据，没有打印任何凭据。

## 结论（先回答 owner）

1. **入站图片：协议有，我们没接。** iLink 的 `MessageItem.type = 2` 就是 `image_item`，协议还定义了图片的 CDN 下载与 AES 解密（`image_item.aeskey`，32 位十六进制）。Tofu 的 微信 适配器把它折成文本 `[image]`，**不产生 `ChannelMedia`**，因此不下载、不落盘、不作为附件进入 Turn。卡点在适配器归一化（`lib/channels/wechat/files.py` 只有 FILE），不在协议、也不在 ingress/media 管线。
2. **出站图片/附件：支持，但图片按“通用文件”发。** 任何文件都走 `getuploadurl` 的 `media_type: 3` + `file_item`（type 4），不是 `image_item`（type 2 / `media_type: 1`）。前置条件：私聊（`kind='uid'`）+ 该会话的入站 `context_token`；附件另需当前登录代际的绑定。失败都有可读 code + provider 原文，`context_expired` 还带“让 owner 再发一条消息”的恢复提示。
3. **引用消息：算一次新的入站，并携带新的 `context_token`。** 协议里 `ref_msg` 是**消息项**（`MessageItem`）上的可选字段，`context_token` 是**整条 `WeixinMessage`** 的字段；引用并回复是一条新的用户消息（`message_type = 1`），有自己的 `message_id`、`create_time_ms` 和 `context_token`。我们代码能识别：`_quote()` 解析 `ref_msg.svr_id` + 引用副本，`normalize()` 同时读取新 token，`BotSession.deliver` 在路由前就刷新线程的 `botReply`。引用内容只作为引用块，不算 owner 的指令。
4. **可操作结论：引用一条消息再回一句话，足以恢复发送能力。** 严格说引用不是必需的——**任何**一条新的入站私聊消息都会刷新 token。最小自证见 §4。注意一个判据修正：出站成功的可靠判据是 `state = sent`，`externalId` 非空只在 iLink 返回 `message_id` 时才成立（文本发送可以只有 `ret`）。

## 1. 入站图片

### 1.1 协议事实

来源：仓库 `docs/CHANNELS.md:1656-1657` 钉住的 iLink 协议
<https://github.com/Tencent/openclaw-weixin/blob/c6643f6f0ac03574eb126f2d69569ea4267cc3c6/docs/protocol.md>
（我实际抓取并核对的就是该 pinned commit；原文引用来自抓取结果）。

- `MessageItem` 类型表：`1 text_item`、**`2 image_item`**、`3 voice_item`、`4 file_item`、`5 video_item`。
- `image_item.aeskey`：`Inbound AES key as 32 hex characters; takes precedence over media.aes_key.`
- CDN 下载第 3 步：`For images, prefer the hex key in image_item.aeskey, then image_item.media.aes_key. If neither is available, use the downloaded image bytes as plaintext.`
- 公共项字段：`Common item fields include create_time_ms, update_time_ms, is_completed, msg_id, and an optional ref_msg containing a referenced message item.`
- `WeixinMessage.context_token`：`Conversation context for replies`；`message_type`：`1 user, 2 bot`。

即：**图片有独立消息类型，也有协议规定的下载/解密路径**，不是“协议不给媒体”。

### 1.2 我们的实现：只留占位文本，不建媒体

- `lib/channels/wechat/protocol.py:95-96` — `type == 2` 只追加字符串 `[image]`。
- `lib/channels/wechat/transport.py:80` — `media` 只从 `files.normalize_file(item)` 收集。
- `lib/channels/wechat/files.py:94-95` — `normalize_file` 对 `type != 4` 直接 `return None`。
- `lib/channels/wechat/transport.py:82-83` — 文本只剔除 `type == 4`（FILE），图片仍以 `[image]` 留在正文。

代码搜索（无任何 `image_item` 解析）：

```
$ git grep -n "image_item" -- lib tests
(无输出)
```

单元级实测（构造 iLink 入站图片帧，含 `aeskey/mid_size/media`）：

```
IMAGE  text='[image]' media=() reply={'contextToken': 'ctx-new'} quote_id='' quoted=None
IMAGE  normalize_file(type=2) -> None
```

→ 结果：`Inbound.media` 为空，`ingress` 不会下载；模型只看到 `[image]`（有 caption 时是 `caption [image]`）。

### 1.3 卡在哪一层

不是协议层，也不是 ingress 层，而是 **适配器归一化层**：

- 缺少类似 `normalize_image(item)` 的函数，把 `image_item`（`aeskey`、`mid_size`、`media.full_url` / `encrypt_query_param`）变成 `ChannelMedia('image', …, token=…)`。
- 另一个实现细节：`files.download` 的 key 解码只接受 **base64(16 原始字节)** 或 **base64(32 位十六进制字符串)**（`lib/channels/wechat/files.py:121-124`）。图片的 `image_item.aeskey` 是**裸 32 位十六进制**，base64 解出来是 24 字节，会被 `len(key) != 16` 拒绝；接图片时必须在归一化里适配 key 编码（例如把 hex 字符串 base64 后再放入 `ChannelMedia.token`，与发送端 `files.py:91` 的写法一致）。

### 1.4 下游已经就绪（FILE 走通了整条链）

- `lib/channels/bots/session.py:300` — 微信事件只要有 `event.media`，就把 transport 作为 `MediaPort` 传进 ingress。
- `lib/channels/media.py:55-101` — `resolve_event_media` 下载 → `ingest_received_file` 落为 owner-scoped retained attachment（`status='attached'`）。
- `lib/channels/delivery.py:143-150`、`289-291`、`314-316` — 把已落盘的 `attachment` 放进 Turn projection 的 `attachments`。
- `docs/CHANNELS.md:1122-1125` — 这些 attachments（`TurnMediaAttachment`）让模型投影显示图片/文档文本。

因此只要 `normalize()` 为图片产出 `ChannelMedia`，下载、落库、多模态投递都会自动发生；当前唯一缺口是那一步归一化。最小修复建议（未实施）：`files.py` 增 `normalize_image`，`transport.normalize` 收集 `type == 2` 并从正文剔除它，补 `tests/channels` 用例。

## 2. 出站图片/附件

### 2.1 能力与前置条件

- `lib/channels/wechat/transport.py:154-167` — `send_attachment`：`if kind != 'uid' or not context: return failure('unsupported_target', '微信 files require a private chat with an inbound context')`。即**仅私聊 + 必须有该会话的入站 `context_token`**。
- `lib/channels/wechat/files.py:47-52` — 上传参数里 `media_type: 3`（协议：1 图片、2 视频、**3 文件**、4 语音）。
- `lib/channels/wechat/files.py:89-91` — 发送项固定为 `{'type': 4, 'file_item': {...}}`。
- 契约：`contracts/channels_v1.schema.json:54` — `"wechat": {..., "attachments": true}`；`docs/CHANNELS.md:1546-1547` — “Files go as original generic FILE items in private chats.”
- 附件还有第二道门：`lib/channels/bots/session.py:131-133` — 线程的 `botReplyBinding` 必须等于条目的 `attachmentBinding`，否则 `unsupported_target`，文案 `'The current 微信 bot needs a new message in this chat'`；`docs/CHANNELS.md:1555` — 换登录后旧草稿/旧附件不会用新凭据补发。
- outbox 侧同样只允许私聊附件：`lib/channels/outbox.py:274-275` — `'Personal 微信 supports file sends only in private chats'`。

**结论**：出站“图片”实际是 FILE 消息（文件名 + 字节），不是微信内联图片气泡。微信客户端会不会把 `.png` 的 FILE 渲染成图片，未核实（见 §6）。

### 2.2 失败时的可读原因

- 文本发送：`transport.py:145-147` → `unsupported_target`（没有入站上下文 / 非私聊）。
- 附件：`transport.py:155-163` → `unsupported_target` / `auth_failed`；`files.py:43-44, 58-88` → `attachment_rejected` / `not_connected` / `auth_failed`，每条都说明“文件消息没发出”。
- provider 拒绝：`lib/channels/wechat/protocol.py:61-84` — `-2` 且 `errmsg` 以 `prepare failed` 开头才是 `context_expired`，其余 `-2` 是 `invalid_input`，`-14` 是 `auth_failed`，都保留 provider 原文。
- 给 owner 的可读提示：`lib/channels/tools.py:292-305` —
  `'The chat's 微信 reply context expired: the owner must send ClawBot a new message in this chat (a QR re-login is not needed), then send again.'`
  并附 `Provider reason: iLink sendmessage returned -2: prepare failed`。
- 出站引用被明确拒绝：`contracts/channels_v1.schema.json:54`（`quoteReply: false`）+ `lib/channels/outbox.py:277-280` → `reply_to_unsupported`；`docs/CHANNELS.md:1653-1660` 记录了 Tencent 合作者明确排除 bot 原生引用发送。

## 3. “引用一条消息再发送”算不算新的入站

### 3.1 协议字段

- `ref_msg` 是 **`MessageItem` 的可选字段**（“an optional `ref_msg` containing a referenced message item”），不是消息类型。
- `context_token` 是 **`WeixinMessage` 的字段**（“Conversation context for replies”）。
- 引用回复因此仍是一条 `message_type = 1` 的新用户消息，带自己的 `message_id`、`create_time_ms`、`context_token`。

### 3.2 我们的归一化

- `lib/channels/wechat/transport.py:48-66` — `_quote(items)` 读 `ref_msg`：`svr_id`（被引消息的 server ID）、`message_item`（引用副本）、`title`（摘要）；副本里的 FILE 变成 `QuotedAttachment`。
- `lib/channels/wechat/transport.py:69` — 只要 `message_type != 1` 才丢弃；引用不改变这一点。
- `lib/channels/wechat/transport.py:77, 86` — 每条消息自己的 `context_token` → `Inbound.reply = {'contextToken': …}`。
- `lib/channels/wechat/transport.py:87` — 引用信息 → `quote_message_id` + `quoted`。
- `tests/channels/test_bot_quotes.py:57-74` — 微信引用用例（`svr_id`、`message_item`、`title` 兜底）；`tests/channels/test_bot_quotes.py:78+` 覆盖 quote 进入 ingress。
- 事件身份：`lib/channels/bots/session.py:344-353` — 新消息按 provider message ID 铸造新的 external ID，不会与“被引用的那条”合并/去重。
- token 落库：`lib/channels/bots/session.py:294-295` — `deliver` 对每条带 `reply` 的入站先 `remember_reply`（**在路由/策略之前**）；`306-314` 写入线程 `botReply`，并刷新 `botReplyBinding`。

实测（构造带 `ref_msg` 的引用回复帧）：

```
QUOTE  text='那就再试一次' quote_id='9876543210' quoted='之前那条' reply={'contextToken': 'ctx-new'}
```

即：同一条新消息里，**指令文本、引用副本、新 context token 三样都在**。

### 3.3 引用内容的地位

- `lib/channels/quotes.py:1-24` — 核心在 ingress 解析一次：outbox → 已记录事件 → 平台副本 → 平台按 ID 查一条（微信未声明 lookup）。
- `docs/CHANNELS.md:1831` — 微信行：`ref_msg.svr_id`、副本 `ref_msg.message_item`，否则 `title`，**无 lookup**。
- `docs/CHANNELS.md:1807-1815` — owner 命令的引用走 `replyQuotes`，`content` 保持逐字不变；任何 authority 读取都不看引用（引用一条“批准 xxx”不构成批准）。

结论：微信引用**是**新的入站、**带**新的 `context_token`，我们**能**识别并把引用内容当上下文展示；但它不是 owner 的新指令。

## 4. 可操作结论与最小自证

**结论**：owner 在 ClawBot 私聊里“引用一条消息 + 回一句话”可以恢复发送；不引用、只发一句话也一样。依据：token 随任意新入站消息刷新（`session.py:294-295, 306-314`；`docs/CHANNELS.md:1608-1610` 明确写 “Recovery for `context_expired` is the peer's next message to the bot”）。

### 最小自证步骤（不改 live 数据）

1. **owner 动作**：在微信 ClawBot 私聊里长按任意消息 → 引用 → 发送一句话（例如“在吗”）。
2. **看入站计数**（只记数量，不记内容；`lib/channels/wechat/transport.py:136-137`）：
   ```
   rg -a "wechat getupdates returned" logs/app.log | tail -3
   ```
   期望：`[Channels] wechat getupdates returned 1 message(s), 1 from users`
   若长期只有 `0 from users`，说明 iLink 没把这条消息投给 bot，后面都不用试。
3. **看线程前进**：问 Tofu `channel_threads(channel="wechat")`，私聊线程的 `lastEventAtMs` 应前进到这条消息的时间
   （`lib/channels/service.py:79` 暴露该字段；`lib/channels/ingress.py:248, 260` 在摄取时推进；`session.py:353` 由 provider 时间换算）。
4. **再发一条**：`channel_send` 新建一条文本（**不要**复用失败条目的 idempotency key），然后 `channel_outbox(item_id)`：
   - 期望：`state: "sent"`；`error` 为空。
   - `externalId`：只有当 iLink 的 `sendmessage` 返回 `message_id` 时才非空（`transport.py:195-196` → `{'ok': True, 'externalId': …}`；`outbox.py:677-680` 把它写进条目）。**`externalId` 为空不等于失败**，文本发送的可靠判据是 `state = sent`。
5. **若仍失败**：
   - `context_expired`（`-2 prepare failed`）→ 新消息没有被 iLink 接受，或 token 仍过期；换一条新消息再试。
   - `auth_failed`（`-14` / HTTP 401/403）→ 登录会话失效，才需要重新扫码。
   - `unsupported_target` → 不是私聊，或该线程从未入站。

### 两个容易踩的坑

- **失败条目是终态**：`tests/channels/test_wechat_outbox_status.py:74`（`state='failed', error='context_expired'`）。用同一个 idempotency key 再 `channel_send` 只会拿回那条失败记录（同文件 `:81-84`），必须**新建**发送。
- **旧登录代际的附件草稿**：即使来了新消息，`botReplyBinding` 与草稿的 `attachmentBinding` 不匹配仍会拒绝（`session.py:131-133`，`docs/CHANNELS.md:1555`）；附件要重新发起。文本发送没有这道代际检查（`transport.py:143-152`）。

## 5. 验证记录（命令与真实输出）

```
$ PYTHONPATH=$PWD .venv/bin/python3 -c "import lib; print(lib.__file__)"
/mnt/rangehow/.../project-worker-.../lib/__init__.py        # worktree 自身，不是共享 checkout

$ git grep -n "image_item" -- lib tests
(无输出)

$ PYTHONPATH=$PWD .venv/bin/python3 - <<'EOF'   # 构造图片帧 + 引用帧
...
EOF
IMAGE  text='[image]' media=() reply={'contextToken': 'ctx-new'} quote_id='' quoted=None
IMAGE  normalize_file(type=2) -> None
QUOTE  text='那就再试一次' quote_id='9876543210' quoted='之前那条' reply={'contextToken': 'ctx-new'}
NOTOKEN reply={} (send would refuse unsupported_target)

$ PYTHONPATH=$PWD .venv/bin/python3 -m pytest -q -p no:cacheprovider \
    tests/channels/test_bot_wechat.py tests/channels/test_bot_quotes.py \
    tests/channels/test_wechat_files.py tests/channels/test_wechat_file_edges.py
58 passed in 16.32s
```

## 6. 未核实 / 边界

- **没有对真实微信/iLink 收发**（遵守“不改 live 数据”）。入站图片、引用消息的线上 wire 形状来自 pinned 协议 + 我们的单元测试，不是抓包。
- 引用消息在微信客户端上是否**总是**作为带 `ref_msg` 的单条消息发出（而不是客户端另发一条），未实测；协议与我们的用例都按 `ref_msg` 在 `MessageItem` 上处理。
- 出站 `.png` 以 FILE（`media_type: 3`）发出后，微信客户端是否显示为图片气泡，未核实；协议只说明它是一条 FILE。
- `externalId` 是否出现取决于 iLink 是否返回 `message_id`；不要把“空 externalId”当成发送失败。
- 本报告只描述现状与最小修复建议，**未修改任何 live 数据或产品代码**。
