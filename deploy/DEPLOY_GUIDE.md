# ToFu Studio 收款、签发与发布手册

[产品方案与成本测算](../docs/COMMERCIALIZATION.md) · [官网](../site/index.html) · [课题组预算说明](../site/lab-brief.html)

## 收款渠道与首单建议

首批主推 **Pro 早鸟年卡（¥199 / $99，365 天，个人 1 席，最多 5 台设备）**，卖点是开箱即用的商业发行版、模型接入与首次导出协助。模型与算力由用户自备。源码自建用户免费享有全部本地功能。

按买家客群和收款主体分层，不把爱发电作为主渠道：

| 客群 | 推荐收款方案 | 核款与发货方式 |
|---|---|---|
| 海外个人（USD） | **MoR 代理收款**：[Creem](https://www.creem.io)、[Lemon Squeezy](https://www.lemonsqueezy.com) 或 [Paddle](https://www.paddle.com)（代处理全球 VAT/销售税、自动开收据/发票、支持外卡/Apple Pay/PayPal），或合规主体的 [Stripe Payment Links](https://docs.stripe.com/payment-links) | 在平台后台核实已支付订单，运行 `tofu license mint --preset early-bird --order <ORDER_ID> --currency USD --amount 99 --message en` 签发并回复客户（也可按需把公开结账链接填入 [checkout.js](../site/checkout.js)） |
| 国内个人（CNY · 冷启动） | 微信 / 企业微信 / 支付宝直接收款（0% 抽成，同步做 1 对 1 安装与首次导出协助）；或使用支持支付宝/微信的 MoR 链接 | 核实到账后运行 `tofu license mint --preset early-bird --order WX-<单号> --currency CNY --amount 199 --message zh` 一键出码并交付 |
| 国内个人（CNY · 规模化与报销） | 注册个体工商户或一人有限公司，开通微信支付商户 / 支付宝官方收款，具备开具电子增值税普通发票能力 | 核实到账后签发离线授权码并按需开票，可将结账链接填入 [checkout.js](../site/checkout.js) |
| 高校课题组与企业 | 先发 14 天试用码验收，确认采购后按合同对公转账并开具正式发票 | 先跑 `tofu license mint --preset lab-pilot` 发试用码；对公入账后按合同席位和年限签发正式 `lab` / `enterprise` 授权码 |

**不要用付款截图、买家口头订单号、网页跳转或未经验证的回调作为付款凭证。** 核对收款后台的实付金额、币种和状态后再签发，并核实收件人身份。不要将授权码发给仅持有订单号的陌生邮箱。

## 全图形化 3 步开售（零代码、零命令行，推荐）

如果你不习惯使用命令行，整套「初始化密钥 → 让公开安装包认你的凭证 → 收到钱签发激活码」已经可以 **100% 在浏览器里点按钮完成**：

1. **打开签发台并一键开启保护**
   - 在本机 ToFu 左下角打开 **设置 → 系统 → 版本与授权**，点击右上角 **「打开商业签发台 ↗」**（或直接打开本机 `/admin`）。
   - 如果页面提示当前处于开放模式，点击 **「一键开启私有保护并前往登录」**（忘记密码可先在同一卡片内点开「重设管理员密码」），登录后即进入图形化签发台。
2. **一键初始化密钥并把公钥粘进 GitHub 网页**
   - 在签发台「发码」页点 **「一键初始化 Ed25519 签名密钥」**，并把电脑数据目录下的 `licensing/` 文件夹复制加密备份到网盘或 U 盘。
   - 点 **「复制公钥值（粘贴到 GitHub）」** 和 **「去 GitHub 粘贴公钥 ↗」**，在 GitHub 网页点绿色按钮 **New repository variable**：Name 填 `TOFU_DISTRIBUTION_PUBLIC_KEYS`（也可点「复制变量名」），Value 粘贴刚复制的公钥值，点 **Add variable**。
   - 切到签发台 **「发布与部署」** 标签，点 **「打开桌面端打包页 ↗」** 点 **Run workflow**（或在 GitHub Releases 网页点发布新版本），全平台安装包即自动编成需要凭证升级 Pro 的商业版。
3. **收到付款后一键出码交付**
   - 国内推荐直接微信 / 支付宝收款；海外推荐注册网页版 MoR（Creem / Lemon Squeezy / Paddle）。
   - 确认到账后回到签发台「发码」页，点上方 **「一步填好常用订单」**（如「微信/支付宝 · ¥199 早鸟年卡」或「海外 MoR · $99 早鸟年卡」），填上买家称呼，点 **「立即签发离线授权码」**，再点 **「复制中文微信发货话术」** 或 **「复制英文邮件话术」** 发给买家，最后点 **「记录交付」** 即可。

---

## 第一步：命令行离线签发（可选，与图形化签发台互通）

推荐直接使用内置离线命令 **`tofu license`**（[cli.rs](../packages/tofu-front-rs/host/src/licensing/cli.rs)），无需专门启动 Web 后台，也与私有管理台 `/admin#subscriptions` 共享完全相同的 `licensing/` 文件格式与跨进程文件锁 `issuer.lock`。

默认签发库位于 Git 仓库之外的 `~/.tofu-issuer`（可通过 `--vault <DIR>` 或 `TOFU_ISSUER_DIR` 指定，权限自动设为 `0700` / `0600`）：

```sh
# 1. 生成 Ed25519 签发密钥对并登记公钥（私钥仅存本机 ~/.tofu-issuer/licensing/issuer_key.json）
tofu license init

# 2. 随时查看密钥 ID、编译时公钥配置、预期构建指纹及收款汇总
tofu license status
```

**立刻加密备份 `~/.tofu-issuer/licensing/` 目录**（包含 `issuer_key.json`、`public_keys.json`、`issued.json`、`revoked.json`）。私钥绝对不要放进 Git 仓库、公开网站、CI Secrets 或客户安装包。

## 第二步：把公钥嵌入公开发布的商业安装包

`tofu license init` 会输出一行编译时公钥配置，例如：

```text
TOFU_DISTRIBUTION_PUBLIC_KEYS=<base64url-ed25519-public-key>
```

（注意：这里只包含**公钥**，可以安全公开，任何人都无法用公钥伪造授权码。）

### 方式 A：GitHub Actions 自动发布商业发行版（推荐）

1. 打开 GitHub 仓库的 **Settings → Secrets and variables → Actions → Variables**。
2. 新增仓库变量 **`TOFU_DISTRIBUTION_PUBLIC_KEYS`**，值填 `tofu license init` 输出的公钥列表（轮换密钥时用英文逗号分隔保留所有仍在用历史公钥，如 `key1,key2`）。
3. 推送新版本 tag（例如 `v0.20.1`）后，[.github/workflows/release.yml](../.github/workflows/release.yml) 与 [.github/workflows/desktop.yml](../.github/workflows/desktop.yml) 会自动将该公钥编进 `tofu-server`，并在 CI 冒烟步骤打印 `tofu-server license build-info --json` 的 `embedded/<sha256>` 指纹且验证商业包拒绝执行签发命令。
4. 未设置该变量时（如社区 Fork 或本地 `cargo build` 源码自建），构建自动保持开源自建模式（`self_hosted`，无本地功能限制）。

### 方式 B：本地构建商业发行版与离线验收

```sh
TOFU_DISTRIBUTION_PUBLIC_KEYS="<你的公钥>" bash scripts/build_desktop_bundle.sh

# 核对编出的二进制确实固化了公钥（应返回 mode: commercial 及 embedded/<sha256>）
./target/release/tofu-server license build-info --json
```

在独立测试环境启动该商业包：
- 未激活前打开 `/api/v4/licensing/status`，`tier` 应为 `community`，`verification` 应为 `embedded/<sha256>` 且与 `tofu license status` 的 `expected_verification` 完全一致；
- 删除或篡改运行时环境变量 `TOFU_LICENSE_PUBLIC_KEYS` 后重启，仍应保持 `community`；
- 粘贴 `tofu license mint` 签发的测试码激活，核对版本、到期时间与完整导出正常。

## 第三步：日常发码、续期、退款与对账

### CLI 速查（推荐日常使用）

```sh
# 签发国内个人早鸟年卡并直接打印中文发货话术
tofu license mint \
  --preset early-bird \
  --order WX-20261224-01 \
  --currency CNY --amount 199 \
  --name "张同学" --email "zhang@example.com" \
  --message zh

# 签发海外 MoR 订单并打印英文发货话术
tofu license mint \
  --preset early-bird \
  --order CREEM-20261224-01 \
  --currency USD --amount 99 --cost 5.50 \
  --name "Alice" --email "alice@example.com" \
  --message en

# 签发课题组 14 天免费试用码（25 席，不记收款）
tofu license mint --preset lab-pilot --name "清华大学 NLP 组" --message zh

# 离线核验任意授权码（断网可用）
tofu license verify "tofu.license.v1.<payload>.<sig>"

# 标记已交付 / 按原截止日续期 / 全额退款并永久吊销
tofu license deliver <LICENSE_ID>
tofu license renew <LICENSE_ID> --order WX-20271224-01 --currency CNY --amount 199 --days 365 --message zh
tofu license refund <LICENSE_ID>

# 查看待发货或全部台账 / 导出不含授权码密钥的财务对账 CSV
tofu license list --filter pending
tofu license export-csv --out ~/tofu-sales-reconcile.csv
```

说明：
- **唯一订单号**：不同渠道建议带固定前缀（如 `WX-`、`ALI-`、`CREEM-`、`LS-`、`PADDLE-`、`LAB-`），重复订单号会直接被台账拒绝，防止重复发码。
- **有效天数与宽限**：付费订单必须为正整数天数，默认离线宽限 `0` 天；新购自签发日起算，续期从「原到期日与当前时间中较晚者」叠加新购天数。
- **批量码池**：如外部平台需预先导入卡密，可加 `--count 20 --out pool.csv`（自动 `0600` 权限）；但请注意限期授权从签发日起计时，年卡优先采用「核款后即时签发」。
- **退款与吊销**：先在收款平台完成真实退款，再执行 `tofu license refund <LICENSE_ID>` 记录退款并写入 `revoked.json`。离线副本需同步吊销清单才会提前失效。

### Web 可视化签发台（可选，与 CLI 共用同一台账）

如果偏好图形界面管理 `/admin#subscriptions`，可用同一套私有目录启动仅监听回环地址的私有实例（切勿用开放模式 `TOFU_AUTH_MODE=open`）：

```sh
TOFU_DATA_DIR="$HOME/.tofu-issuer" TOFU_AUTH_MODE=private \
  ./target/release/tofu-server --listen 127.0.0.1:15100
```

用该实例的管理员凭据登录后打开 `http://127.0.0.1:15100/admin#subscriptions` 即可查看台账、开售检查、手动核款签发与续期退款。请确保签发机仅商家本人访问，且不要把商业发行版二进制用作签发机（验签端会自动禁用全部签发接口）。

> **历史爱发电兼容（可选）**：如仍有存量爱发电订单需要查单，可在私有签发机的 `<vault>/config/payments.json` 配置 `afdian.user_id`、`afdian.token` 与 `afdian.early_bird_sku`（取真实订单 `sku_detail[0].sku_id`），在 `/admin#subscriptions` 中按订单号核验签发；不使用爱发电时可完全省略该文件。

## 公开网站配置

发布整个 `site/` 目录即可，无需前端构建步骤。

在 [checkout.js](../site/checkout.js) 中只填写经核验的公开 HTTPS 结账链接（如 Creem / Lemon Squeezy / Paddle / Stripe / 自建合规收银台）和可选的公开直连微信号：

```js
const checkoutLinks = {
  early: { USD: 'https://www.creem.io/payment/prod_xxx' },
  monthly: {},
  annual: {},
};

const directContacts = {
  wechat: 'your_wecom_or_wechat_id',
};
```

- 未填写结账链接的方案与币种会自动走干净的**直连购买与开票询价弹窗**（含预填订单草稿、邮件直达与可选微信号一键复制），不再强制引导至爱发电。
- 严禁在 `site/` 中放入私钥、API 凭据、客户信息或授权码。
- 价格或商务邮箱变动时，统一编辑 [价格目录](../contracts/commercial_offers_v1.json) 并运行 `make contracts`，同步更新服务端、前端与 `site/offers.generated.js`。

## 开售检查

每次公开发版或轮换密钥前，确认以下三项：

- **签发密钥**：运行 `tofu license status`，确认 `issuer_status` 为 `ready` 且已对 `<vault>/licensing/` 完成离线加密备份。密钥损坏时从备份恢复 `issuer_key.json` 与 `public_keys.json`，切勿通过盲目轮换掩盖丢失。
- **客户安装包公钥指纹**：对实际发布给用户的安装包运行 `tofu-server license build-info --json`（或登录后读取 `/api/v4/licensing/status` 的 `data.verification`），确认值为 `embedded/<sha256>` 且与 `tofu license status` 的 `expected_verification` 逐字一致。`unrestricted` 表示未编入公钥，`runtime/` 表示仅运行时配置，均不得作为正式商业发行版分发。
- **结账与交付演练**：用未登录浏览器核对 `site/index.html` 的价格、币种、结账链接或直连方式，并在独立客户机完成一次「激活测试码 → 验证版本与到期日 → 完整导出」闭环验收。

## 会员任务库（可选）

在商家控制的独立验签服务开启。签发机、公开网站和客户电脑都不需要暴露商家接口。会员服务尚未配置时，不要对外承诺在线更新。

1. 使用单独的数据目录，固定签发机构的公开验签密钥。为用户配置真实账号。通过受信的 HTTPS 登录网关，在同一域名提供 `members.html`、`members.js`、`members.css`，仅代理 `GET /api/v4/licensing/workflows`。网关需将登录会话映射到该用户的 ToFu 认证凭据，并移除访客自带的身份头。拒绝匿名访问，禁止共享管理员凭据、开放模式和代理缓存。不要把通用工具、文件下载、静态数据目录或管理台开放给会员。
2. 私下从签发机同步 `licensing/issued.json` 和 `licensing/revoked.json` 到验签服务，仅服务账户可读。签发机从未吊销且确认没有历史吊销时，才可将初始吊销列表设为 `[]`。缺失或损坏会阻止读取。不得复制 `issuer_key.json`、支付凭据或整个数据目录。
3. 在原订单渠道确认购买者及服务账号。将下列示例的字段替换成真实绑定和任务，原子写入验签服务私有目录 `licensing/member-workflows.json`。同一个授权 ID 只绑定一个账号，租户必须和签发时一致，个人订单用 `null`。不要把这里的任何私有文件放入 `site/`、日志、安装包或代码库。

```json
{
  "revision": "r1",
  "workflows": [{"title": "示例任务", "prompt": "请核对附件中的数据与结论，列出缺失的依据。"}],
  "grants": [{"license_id": "lic_pro_example", "owner_user_id": 31, "tenant_id": null, "account_user_id": "acct_31"}]
}
```

4. 分别用未购买和已购买的独立账号核验 403 与 200。确认响应只返回版本与任务，切换账号后不能复用旧响应。续期或退款后立即同步 `issued.json` 和 `revoked.json`。

## 部署参考

[商业部署示例](docker-compose.commercial.yml)和 [Caddy 配置](Caddyfile)可用于评估反向代理与静态站点路径。正式使用前核对镜像、域名、访问控制及持久化卷。公开站点可以单独托管。商家签发机无需暴露任何公网端口。
