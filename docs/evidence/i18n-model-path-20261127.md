# i18n 翻译与审校模型路径：独立复核证据（2026-11-27）

## 结论及范围

- 原样 `scripts/translate_i18n_locales.py` 在未命中缓存时，翻译和审校均向 `/v1/chat/completions` 发出 `model`、`messages`、`max_tokens`、`temperature`，**不发送 `tools`**。本次隔离假 HTTP 接收端实测了两阶段请求；它没有运行 Tofu 后端或真实 provider，**不证明真实派发**。
- 按本次检出源码，兼容入口以 `tools` **键是否存在**分支：缺省是 task-backed，显式 `tools: []` 是 direct 单次 completion。不得把给原请求加 `tools: []` 的 relay/direct 试验当作原样 CLI task-backed 的证据。实际 task 的 provider、wire model、工具列表和回答模型均 **unknown**。
- 两个目标名称仅是待查询字符串。由于没有找到符合本次限制的、对这两个目标作服务端字段投影且确定只读的运行时接口，本次**没有查询运行态模型数据**：

  | 查询目标（不是已确认的 logical ID） | 当前 exact logical ID | creator | registration ready | enabled / 当前路由 | 不同 family |
  |---|---|---|---|---|---|
  | `deepseek-v4.1-flash-1017` | unknown | unknown | unknown | unknown | unknown |
  | `gpt-6.2-sol` | unknown | unknown | unknown | unknown | unknown |

  unknown 不等于不存在、未注册或禁用；也不预测未来状态。`enabled` 是不同路由实体上的开关，不是单一的 Model 开关；ready 和 enabled 都不单独证明可调用。要核实，需要获得对**指定模型**仅返回确切 logical ID、creator、registration ready 及各 relevant enabled/路由结论的安全只读投影；要证明某次原样 CLI 的实际 dispatch，还需独立的、允许观察且无私人内容的 dispatch 证据。
- 继续遵守现有指引：翻译和审校用**两个不同 model family 的强模型**（`frontend/src/i18n/AGENTS.md:8-15`；`scripts/translate_i18n_locales.py:17-25`；`docs/FRONTEND_ARCHITECTURE.md:1241-1249`）。脚本只要求两参数存在，不强制验证 family/creator，也不验证响应 creator/family（脚本 `:1003-1007,1032-1033,491-497`）。不能把这条指引说成已证明上述两个目标不同族或已开通。

## 来源、时间与安全边界

- 源码检查基线：`415419814a3024be8d05622fab022de03cc4efe7`。最初检查于 `9d7687896917306446133ab0c0bfd5d6a3703351`；提交前再次快进到 `83331c4aef7f3bb55ab003e15bbacbe0122ea299`，核对本报告引用的 CLI、兼容路由、配置、model-routing 与相关契约文件没有变化。脚本 SHA-256：`a4384bcc03935fb8110b5c1d20f1ac5c4f55dda70889bba89fc920b0069b5530`。检出基线不是运行服务构建版本的证明。
- 假 HTTP 测试于 **2026-11-27 06:56:08–06:56:09 UTC** 执行；具体断言、输出和可复跑代码见下。运行态只读接口的静态安全核查于 **06:31:20 UTC** 完成。
- 只读取相关项目源码/契约和自己创建的合成临时文件；未搜索、读取或展开历史对话、历史 tool round、真实浏览器标签、日志、真实凭据/回调或私人数据。没有运行时模型查询、在线模型调用、外部写入、provider 增加或真实凭据处理。测试的所有文件、缓存和 HTTP 服务都在新建临时空间/本机临时端口内；没有修改正式 locales、shared `translation-sources.json`、脚本或产品文件。

### 为什么没有查询运行态

1. `GET /v1/models` 的契约没有选择目标或字段的参数（`contracts/api_v1.yaml:4258-4267`）；实现返回多个模型、provider 偏好及 pending wire IDs（`lib/compat/openai.py:332-390`），不是本次所需的最小字段投影，而且出现于列表不等于 ready 或可完成一次派发。
2. Model-routing 聚合读回完整 document（`lib/storage_authority_sql/operations_pkg/_model_routing.py:66-76,108-116`）；不能先展开完整记录再在客户端过滤，来冒充服务端的最少字段查询。
3. `GET /api/v1/model-routing` 看似只读，但源码可能刷新旧 key hint 并执行写入（`routes/api_v1/providers.py:292-350`）；本次**未调用**。没有探查或处理真实凭据。
4. `lib/model_routing/registration.py:210-213` 定义 ready 判定；`lib/model_routing/candidate_compiler.py:388-455` 还检查 offering、access、connection 等多种条件。静态代码无法替代某一时刻的运行态结果。

## 原样 CLI、工具与模型归属

1. 请求体构造和缓存：`scripts/translate_i18n_locales.py:436-479`。`max_tokens=32000`、`temperature=0`，两条消息的角色为 `system`、`user`；没有 `tools`、`tool_choice`、creator 或 `stream`。缓存键是请求体的 SHA-256；命中缓存时不发请求。脚本只从响应中取 message content（`:491-497`），没有验证响应的 model；缓存文件或请求中的模型名都不能证明回答模型。
2. 字符串翻译后对有效结果审校：脚本 `:688-695,698-750`；只有审校标记问题时才可能由翻译模型仲裁（`:760-783`）。未完成的 glossary 也可引发额外翻译/审校/仲裁请求（`:872-910`）。本实验的空 glossary、无审校问题只产生两次请求，不能推广为任何真实运行都恰好两次。
3. `routes/compat_openai.py:98-106,121-160,184-207,215-232`：无 `tools` 时解析路由并创建、启动 task，`saved_conversation=False`，同步响应带 `task_id`。这是**源码语义**，不是本实验中的真实后端观测。
4. 显式 `tools` 包括 `[]` 时，兼容入口转到 `routes/api_v1/chat_direct.py:115-139,330-347,372-398`：单次 direct completion、不执行服务端工具循环，返回 `X-Tofu-Request-Id` 而非可轮询 task；非数组如 `null` 不等价于缺省，而被校验拒绝（`lib/compat/openai.py:93-121`）。空数组也不保证原样出现在上游请求中，构造器仅在 `tools` 非空时写入该字段（`lib/llm/body/_build.py:165-173`）。
5. 无 `tools` 时，不触发显式工具请求关闭 search/fetch/MCP 的配置分支（`lib/compat/_common.py:262-279`）；普通 task 配置中 search 默认 `multi`、fetch 默认开启（`lib/tasks_pkg/model_config.py:116-126,178-184`），由 registry 等条件装配（`:230-265,378-416`；`lib/tools/registry/_build.py:870-889,966-985`）。这**不证明**某次真实请求实际暴露或执行了哪些工具。
6. 兼容路由从请求提取可选 creator/provider 提示后解析模型（`routes/model_routing_adapter.py:119-160`）；按目标字符串先找精确 ID，再有 canonical 匹配回退；无匹配或多匹配时返回错误（`lib/model_routing/selection_resolution.py:100-177`）。候选资格、选择和部署 wire model 由后续编译/dispatch 决定（`lib/model_routing/candidate_compiler.py:388-455`；`lib/model_routing/dispatch_adapter.py:222-258,347-363`）。原样 CLI 没有 creator 提示；不能只根据字符串或缓存确定 creator、选中 provider/deployment 或物理回答模型。兼容映射还把原输入保存在 `preset`；task 配置可能用它再决定模型（`lib/compat/_common.py:128-131`；`lib/tasks_pkg/model_config.py:133-158`），具体运行行为不能仅凭名称推断。
7. Task 响应尝试从采纳的回答记录归属模型；缺少回答记录且未见切换证据时可回退到请求模型（`lib/compat/_common.py:90-114`；`lib/compat/openai.py:154-175`）。Direct 响应的 model 使用传入的逻辑配置（`routes/api_v1/chat_direct.py:330-336,385-388`；`lib/compat/openai.py:124-136`）。因此即便看见响应 model，也应区分其归属语义和真实物理 provider 证据。

## 隔离假 HTTP 的观测

复制原脚本到全新临时树，构造 `zh/en` 源文案、单个 `ja` 目标、空 glossary 和独立空缓存。假接收端对两阶段分别返回合成译文 `こんにちは` 和空审校结果；一次不带 `task_id`，一次带**合成** `task_id`。它不转发请求、不运行 compat handler，也不是实际 provider dispatch。

| 假响应 | UTC 的翻译 / 审校 | 实际 CLI 进程 | 接收端观测 |
|---|---|---|---|
| 无 `task_id` | 06:56:08.443 / 06:56:08.446 | exit 0 | 依次请求 `synthetic-translator`、`synthetic-reviewer`；两次均无 `tools` |
| 有合成 `task_id` | 06:56:09.063 / 06:56:09.065 | exit 0 | 同上；这**不是** task-backed 路径实验 |

两次试验各捕获两个 `POST /v1/chat/completions`，`Content-Type` 为 JSON、无 Authorization，body 键恰为 `max_tokens,messages,model,temperature`，角色为 `system,user`，`max_tokens=32000`、`temperature=0`；审校输入包含合成译文。每次临时 `ja.json` 的合成结果正确，report 中 `failed={}`，独立缓存各有 2 个文件。fake 响应故意给出非模型标记 `FAKE-NOT-AN-ACTUAL-MODEL`，CLI 仍成功；这只说明本脚本不校验该响应字段，**不证明真实回答模型**。

## 自包含复跑（仅新建临时数据；不访问现有服务）

从仓库根目录执行；脚本只复制指定的受版本控制脚本，在一个新建临时根中运行，客户端与父进程环境均为明确白名单。每次使用临时端口、独立缓存和合成文案。预期两行 JSON 中 `cli_exit=0`、两阶段 `tools_present=false`，最后一行为 `FAKE_HTTP_ONLY`。该命令不清理任何已有数据，留下的目录仅包含本次合成文件。

```sh
set -eu
D=$(mktemp -d "${TMPDIR:-/tmp}/i18n-evidence-replay.XXXXXXXX")
chmod 700 "$D"
cat > "$D/probe.py" <<'PY'
#!/usr/bin/env python3
"""Synthetic CLI-to-fake-HTTP probe; no application backend or real provider."""
import datetime
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

source = Path(sys.argv[1]).resolve()
work = Path(tempfile.mkdtemp(prefix='i18n-fake-', dir=os.environ['TMPDIR']))
key, translated = 'probe.smoke', 'こんにちは'
models = ['synthetic-translator', 'synthetic-reviewer']

def save(path, data):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(data, ensure_ascii=False), encoding='utf-8')

def now():
    return datetime.datetime.now(datetime.timezone.utc).isoformat(timespec='milliseconds')

for with_id in (False, True):
    root = work / ('fake-id' if with_id else 'no-id')
    script = root / 'scripts/translate_i18n_locales.py'
    script.parent.mkdir(parents=True)
    shutil.copyfile(source, script)
    assert hashlib.sha256(source.read_bytes()).digest() == hashlib.sha256(script.read_bytes()).digest()
    i18n = root / 'frontend/src/i18n'
    save(i18n / 'languages.json', {'sources': ['zh', 'en'], 'fallback': 'en',
        'languages': [{'code': c, 'tag': c, 'name': n, 'englishName': n}
                      for c, n in [('zh', 'Chinese'), ('en', 'English'), ('ja', 'Japanese')]]})
    save(i18n / 'locales/zh.json', {key: '你好世界'})
    save(i18n / 'locales/en.json', {key: 'Hello world'})
    save(i18n / 'translation-glossary.json', {'terms': []})
    save(i18n / 'translation-sources.json', {'fingerprints': {}})
    (root / 'home').mkdir()
    received = []

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass
        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
            received.append((self.command, self.path, dict(self.headers), body, now()))
            answer = ({'translations': {key: translated}, 'source_issues': {}}
                      if len(received) == 1 else {})
            response = {'model': 'FAKE-NOT-AN-ACTUAL-MODEL', 'choices': [
                {'message': {'role': 'assistant', 'content': json.dumps(answer, ensure_ascii=False)}}]}
            if with_id:
                response['task_id'] = 'synthetic-task-id'
            wire = json.dumps(response, ensure_ascii=False).encode('utf-8')
            self.send_response(200)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(wire)))
            self.end_headers()
            self.wfile.write(wire)

    server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    origin = 'http://127.0.0.1:' + str(server.server_address[1])
    command = [sys.executable, str(script), '--model', models[0], '--review-model', models[1],
        '--languages', 'ja', '--keys', key, '--api-url', origin, '--jobs', '1',
        '--cache-dir', str(root / 'cache'), '--report', str(root / 'report.json')]
    env = {'PATH': '/usr/bin:/bin', 'HOME': str(root / 'home'), 'TMPDIR': str(root),
        'LANG': 'C.UTF-8', 'PYTHONNOUSERSITE': '1', 'PYTHONDONTWRITEBYTECODE': '1',
        'NO_PROXY': '*', 'no_proxy': '*', 'GIT_CONFIG_NOSYSTEM': '1',
        'GIT_CONFIG_GLOBAL': '/dev/null', 'GIT_TERMINAL_PROMPT': '0',
        'GIT_CEILING_DIRECTORIES': str(work.parent)}
    try:
        proc = subprocess.run(command, cwd=root, env=env, capture_output=True, timeout=30)
    finally:
        server.shutdown()
        server.server_close()
        thread.join()
    assert proc.returncode == 0, f'CLI exited {proc.returncode}'
    assert len(received) == 2
    events = []
    for index, (method, path, headers, body, timestamp) in enumerate(received):
        assert method == 'POST' and path == '/v1/chat/completions'
        assert headers.get('Content-Type') == 'application/json' and 'Authorization' not in headers
        assert sorted(body) == ['max_tokens', 'messages', 'model', 'temperature']
        assert body['model'] == models[index] and body['max_tokens'] == 32000 and body['temperature'] == 0
        assert [m['role'] for m in body['messages']] == ['system', 'user']
        marker = '\n\nEntries:\n' if index == 0 else '\n\nTranslations to review:\n'
        assert marker in body['messages'][1]['content']
        if index == 1:
            assert translated in body['messages'][1]['content']
        events.append({'time_utc': timestamp, 'phase': ['translation', 'review'][index],
            'requested_model': body['model'], 'body_keys': sorted(body),
            'tools_present': 'tools' in body, 'roles': [m['role'] for m in body['messages']]})
    result = json.loads((i18n / 'locales/ja.json').read_text(encoding='utf-8'))
    report = json.loads((root / 'report.json').read_text(encoding='utf-8'))
    assert result == {key: translated} and report['failed'] == {}
    print(json.dumps({'synthetic_response_has_task_id': with_id, 'cli_exit': proc.returncode,
        'events': events, 'ja': result, 'failed': report['failed'],
        'cache_files': len(list((root / 'cache').glob('*.txt')))}, ensure_ascii=False))
print('FAKE_HTTP_ONLY: no real Tofu backend, provider, route or answering model verified')
PY
env -i PATH=/usr/bin:/bin HOME="$D" TMPDIR="$D" LANG=C.UTF-8 \
  PYTHONNOUSERSITE=1 PYTHONDONTWRITEBYTECODE=1 \
  /usr/bin/python3 "$D/probe.py" "$PWD/scripts/translate_i18n_locales.py"
```

### 证据文档复跑校验

2026-11-27 **07:00:21–07:00:22 UTC**，从本文代码块提取并逐字核对已运行的合成 harness 后，在独立白名单环境中执行代码块：两组均 exit 0，各收到翻译、审校两次无 `tools` 请求，report 均为 `failed={}`；`Evidence-document command replay: PASS`。这仍只验证 CLI 到假 HTTP 接收端，真实兼容路由和实际派发的边界不变。
