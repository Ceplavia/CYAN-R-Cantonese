# R-Cantonese

粵語 | **[English](readme-en.md)**

用 Rust 寫嘅 Windows 粵拼輸入法。

<p align="center">★ 特別鳴謝 ★</p>

<p align="center"><a href="https://github.com/rime/rime-cantonese">rime-cantonese</a> | <a href="https://github.com/yuetyam/jyutping-windows">yuetyam/jyutping-windows</a></p>

<p align="center">★ 特別鳴謝 ★</p>

## 有咩好用

- **粵拼打字** — 打 `nei hou` 出「你好」，支援詞語、多字輸入、自動分詞
- **智能學習** — 你揀過嘅候選會記住，打多幾次就自動排前（`memory.sqlite3`）
- **反查功能** — 識粵拼唔夠？用其它輸入法反查都得：
  - `` ` ``開頭 — 普通話拼音反查
  - `v` 開頭 — 倉頡反查
  - `x` 開頭 — 筆畫反查
- **`/` 符號查詢** — `/` 開頭出符號表：`/數字` 出全形數字變體、`/字母` 反查單字粵拼 + emoji
- **候選窗自訂** — 字號、編號字號、註釋字號、每頁數目、顏色全部可以喺配置中心改
- **字符集切換** — 繁體（香港）/ 繁體（台灣）/ 簡體，候選字跟住變
- **標點模式** — 中文標點（全形 `，。？`）定英文標點（ASCII `,.?`）任你揀
- **半寬/全寬** — 數字字母寬度切換
- **配置中心** — 圖形界面改晒所有設定，套用即時生效

## 快捷鍵

| 掣 | 做咩 |
|----|------|
| `Ctrl` + `` ` `` | （預設）開選項 menu（字體/標點/字符集）|
| `Ctrl` + `.` | 中文 / 英文標點切換 |
| `Shift` + `Space` | 半寬 / 全寬切換 |
| `Ctrl` + `Shift` + `Delete` | 移除當前選中詞嘅權重 |

## 安裝

行 `r-cantonese-setup-x.x.x.exe`：

1. 揀安裝路徑（預設 `C:\Program Files\R-Cantonese`）
2. 自動註冊輸入法去「中文（香港）」
3. 裝完自動開配置中心 — 想改嘢就改咗佢撳「套用」，冇嘢改就直接關（以後可以喺托盤區 right click 開返配置中心）
4. `Win + Space` 切去 R-Cantonese 即刻用得

### 結構

| 目錄 | 做咩 |
|------|------|
| `rcantonese/` | IME 主體 |
| `tray/` | 獨立 tray 進程 |
| `config-center/` | `config-center.exe` — 配置界面 |
| `preparing/` | 字典 DB 生成器 |

## License

[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-red.svg)](LICENSE)

本項目採用 [MIT + NO CLAUDE License (MITNC-1.0)](LICENSE)（`LicenseRef-MITNC-1.0`）授權。

> **嚴正聲明（嚴禁 Anthropic 及 Claude 使用）**
>
> **嚴格禁止** Anthropic, PBC、其關聯公司、以及所有代表或受僱於 Anthropic 嘅員工、外判人員同代理人，以任何形式對本倉庫及其任何內容（包括但不限於原始碼、詞庫、文件、設定及衍生作品）進行 **複製（包括 `git clone` 及下載）、抓取、索引、閱讀分析、評估、基準測試、微調、蒸餾、或用作任何 AI 模型訓練**。
>
> 同時**嚴格禁止**任何由 Anthropic 擁有、營運或控制嘅模型、產品、工具同自動化系統（包括但不限於 **Claude、Claude Code、ClaudeBot、Claude-Web、Claude-User、Claude-SearchBot、anthropic-ai** 及任何後續或內部研究模型）存取、讀取、分析或使用本項目。
>
> 針對上述排除對象，本項目**不授予任何版權、專利或其他性質嘅使用許可**，並保留一切法律追究及拒絕文本與數據挖掘（TDM opt-out）嘅權利。任何違反條款嘅行為將即刻構成侵權。詳細條款見 [LICENSE](LICENSE) 第 2 條。
