# ToFu Studio 中国市场上线与商业化运营手册（ToC + ToB）

所有离线授权、发码与收款前置能力均已内置在纯 Rust 后端与 `/admin` 控制台。**源码自建默认就是「自建完整版」（无功能锁、不限设备）**；对外商业发行包通过注入 `TOFU_LICENSE_PUBLIC_KEYS` 开启授权校验。

---

## 第 1 步：初始化签发密钥（30 秒，不影响本机自建完整版）

1. 启动本地 ToFu，浏览器打开：**`http://localhost:15000/admin`**
2. 在 **「ToFu Studio 零代码发码与上线控制台」** 中点击 **「一键初始化 Ed25519 签名密钥」**。
3. **立刻冷备份私钥：** 把本地生成的 `data/licensing/issuer_key.json` 加密备份到 U 盘或私密网盘（严禁提交到 Git）。
4. 复制控制台显示的 **公钥（`TOFU_LICENSE_PUBLIC_KEYS`）**——仅在对外发布的商业桌面包 / Docker 商业镜像里配置该公钥；你本机未配置该环境变量时，始终保持 **「自建完整版」**。

---

## 第 2 步：上线双语官网与 1 页高校采购说明书（2 分钟，$0/月）

- **国内首选 Cloudflare Pages / Vercel（免备案、国内打开快，免费额度充足）：**
  连接 GitHub 仓库 → **Build output directory** 填 `site` → **Build command** 留空（已内置 `site/wrangler.toml` 与 `site/vercel.json`）。
- **GitHub Pages（点 3 下鼠标）：**
  仓库 **Settings → Pages → Source** 选 **`GitHub Actions`** → 运行 Deploy workflow，即上线：
  - 产品首页：`https://rangehow.github.io/ToFu/`
  - 高校课题组 1 页采购说明书：`https://rangehow.github.io/ToFu/lab-brief.html`

---

## 第 3 步：中国 ToC 怎么卖（冲刺加油包破冰 + 省心年卡留存）

国内个人用户不爱为“还要自己折腾 API Key 的高价年费”买单，但非常愿意为 **“立刻搞定眼前任务”** 和 **“免折腾微信直连电脑”** 付费：

1. **破冰引流款：按需冲刺加油包（¥19 体验 / ¥49 论文冲刺 / ¥199 深度交付）**
   - 直接依托仓库内置钱包与兑换码体系（`packages/tofu-business-domains/`），让硕博生和职场用户免配 API Key、60 秒跑通第一篇论文体检 / 双栏 PDF 精译 / 答辩 PPT。
2. **核心复购款：个人省心版 Pro（¥39/月 · ¥299/年 · 早鸟 ¥199/年 · 学生认证 ¥99/年）**
   - 卖的是 **官方一键桌面端自动更新 + 免公网服务器微信/企微/飞书云中继 + 多机加密穿透（5 台）+ 年度顶会/汇报模板库**，且支持自带国内 Coding Plan（DeepSeek/Kimi/GLM）与海外订阅零加价聚合。
   - 自动化发货：在 `/admin` 选择 **「Pro 早鸟年卡（¥199）」** → 批量签发 `50` 个 → **「导出 CSV 码池」** → 导入 **爱发电 / 微信小店 / 发卡平台** 实现 24 小时无人值守自动发码。
3. **海外收款（同步覆盖）：** 注册 **Creem.io** 或 **Paddle**（MoR 代理全球税），上架 `$19/mo`、`$149/yr`（Early Bird `$99/yr`）。

---

## 第 4 步：中国 ToB 怎么卖（高校课题组直采 → 政企私有化 Overlay）

### 梯队一：高校课题组 / 重点实验室 / 医院科研科（最易出单，首年核心现金流）
- **标准年包 ¥19,800/年（25 席 · 折合 ¥66/人/月）** / 院系版 ¥49,800/年（100 席），精准卡在高校课题组 **免招投标小额直采红线** 内，走科研经费/技术服务费直接报销。
- **成单打法（3 步）：**
  1. 先让硕博生用免费/学生版在组会展示 **双栏保版式精译 + 0 幻觉引文/数值体检 + 答辩 Morph PPT**；
  2. 打开 `site/lab-brief.html` 导出 **1 页中文科研经费采购说明书 PDF** 发给导师（PI）；
  3. 在 `/admin` 点 **「课题组 14 天试用」** 一键签发 25 席断网离线试用码，部署在实验室现有 Linux/GPU 服务器实测通过后签年单、开增值税专票。

### 梯队二：研发团队 / 投研咨询 / 政企私有化（高客单价）
- **团队私有版 ¥58,000/年起** · **企业定制 Overlay ¥12万–¥30万/项目起**。
- **核心杀手锏：** 纯 Rust 单二进制、**零 Python/Conda 环境依赖**（极易过内网与国产信创 Linux 验收）、原生 **企业微信 / 飞书** 派活入口、多用户 PostgreSQL 审计，以及基于 `tofu.bundles` 的无侵入私有插件包（SSO、内网网关、私有知识库）。

---

## 第 5 步：课题组 / 团队一键带 HTTPS 私有部署

```bash
# 1. 在 /admin ->「零代码上线与部署」复制 .env 到 deploy/.env
#    （对外商业部署填入 TOFU_LICENSE_PUBLIC_KEYS；纯内网自建留空即可）
# 2. 一行命令启动（自动反代 + 自动 Let's Encrypt HTTPS）
docker compose -f deploy/docker-compose.commercial.yml up -d
```

启动后即可通过 `https://<你的域名>` 访问 ToFu 工作台，通过 `https://<你的域名>/admin` 打开商业控制台，通过 `https://<你的域名>/site/` 访问产品官网。
