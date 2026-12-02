# ToFu Studio 零代码上线与收款运营手册

这是一份**完全不需要写代码、也不需要敲发码命令**的操作手册。所有商业基础设施都已内置到仓库中，按下面 4 步点鼠标即可开卖。

---

## 第 1 步：打开你专属的「零代码商业运营后台」（30 秒）

1. 启动本地 ToFu Studio，浏览器打开：**`http://localhost:15000/admin`**
2. 在页面下方的 **「ToFu Studio 零代码发码与上线控制台」** 中，点一下黄铜按钮：**「一键初始化 Ed25519 签名密钥」**。
3. **立即做一件事：** 把本地生成的 `data/licensing/issuer_key.json` 复制到你的加密云盘或 U 盘冷备份（丢了私钥就无法用同一把密钥继续签发）。
4. 以后收到任何客户付款，直接在这个页面选套餐预设 → 点「立即签发离线授权码」→ 点「复制中文微信发货话术」粘贴发给客户即可！

---

## 第 2 步：零费用自动上线双语官网与课题组采购页（2 分钟）

仓库已经内置了 `.github/workflows/deploy-site.yml` 自动发布流水线，**完全免费、无需买服务器**：

### 方式 A：GitHub Pages（最简单，点 3 下鼠标）
1. 推送代码到 GitHub 后，打开仓库网页 → 点击顶部 **Settings** → 左侧 **Pages**。
2. 在 **Build and deployment → Source** 下拉菜单选择 **`GitHub Actions`**。
3. 顶部点 **Actions** → 选中 **Deploy ToFu Studio Website** → 点 **Run workflow**。
4. 约 30 秒后，你的双语官网与课题组采购页就会自动上线：
   - 主站：`https://rangehow.github.io/ToFu/`
   - 1 页可打印课题组采购说明书：`https://rangehow.github.io/ToFu/lab-brief.html`
   - （有自己域名的话，在 Pages 的 Custom domain 填入 `tofu.studio` 即可自动配好 HTTPS）

### 方式 B：Cloudflare Pages / Vercel（国内访问更快，同样 $0/月）
1. 打开 Cloudflare Dashboard → **Workers & Pages** → **Create** → **Pages** → 连接你的 GitHub 仓库。
2. **Build output directory** 填 `site`，**Build command** 留空，点击 **Save and Deploy** 即可（仓库已配好 `site/wrangler.toml` 与 `site/vercel.json`）。

---

## 第 3 步：接通国内外自动收款（10 分钟）

### 国内用户（早鸟 Pro ¥799/年 · 月付 ¥129 · 24 小时自动发货）
1. 在 **爱发电 (afdian.com)** 或 **面包多** 注册创作者账号，创建「ToFu Studio Pro 早鸟年卡 ¥799」商品，发货方式选「卡密/兑换码自动发货」。
2. 打开你本地的 `http://localhost:15000/admin` → 选择预设「Pro 早鸟年卡」→ 批量数量填 **`50`** → 点「立即签发离线授权码」→ 点 **「导出 CSV 码池」**。
3. 把 CSV 里的授权码粘贴进爱发电卡密池——以后你睡觉时客户下单也会自动收到正版 Ed25519 离线授权码！

### 海外用户（Pro $199/年 · $29/月）
1. 注册 **Creem.io** 或 **Paddle**（MoR 代理全球税务，支持个人开发者提现），创建 `ToFu Studio Pro ($199/yr)` 结账链接。
2. 把结账链接贴到 `site/index.html` 的「Claim Pro / Early Bird」按钮即可收全球信用卡/Apple Pay。

### 高校课题组大单（Research Lab ¥19,800/年 · $2,900/年）
1. 打开你的官网 `lab-brief.html`，点右上角「打印 / 另存为 PDF」，得到一份高质感 1 页中文/英文采购说明书。
2. 在 `/admin` 点「课题组 14 天试用」预设一键生成 25 席试用码，连同 PDF 一起发给导师/实验室博士生——实测通过后按报价单签年单！

---

## 第 4 步：高校课题组或自有云主机一键带 HTTPS 部署

如果客户或你自己需要把 ToFu Studio 部署到一台 Linux 服务器（自带自动申请 Let's Encrypt HTTPS 证书）：

```bash
# 1. 从 /admin ->「零代码上线与部署」复制 .env 到 deploy/.env
# 2. 一行命令启动（自动反代 + 自动 HTTPS）
docker compose -f deploy/docker-compose.commercial.yml up -d
```

启动后即可通过 `https://<你的域名>` 访问 ToFu Studio，通过 `https://<你的域名>/admin` 打开商业后台，通过 `https://<你的域名>/site/` 访问营销官网。
