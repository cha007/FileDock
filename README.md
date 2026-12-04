# FileDock

**FileDock** 是一个本地运行的文件处理工具，参考 **Notepad++** 与 **Beyond Compare**：

- 多标签文本 / 代码编辑器，语法高亮、查找替换、编码与换行符处理
- Markdown 实时预览、JSON 格式化与高亮视图，覆盖常见的文本 / 配置文件格式
- 图片查看：支持 PNG / JPEG / GIF / WebP / SVG 等，← / → 在同目录图片间切换，可缩放与平移
- 文档预览：PDF 逐页渲染（翻页、缩放、适应宽度），Word（.docx / .docm）按标题、正文、列表、表格与图片阅读，旧版 .doc 提取文字；Excel / CSV 表格视图（多工作表、合并单元格、填充色、冻结窗格、条件格式、柱状/条形/折线/面积/饼图、数字与日期格式，另支持旧版 .xls），PowerPoint 版式与主题色、表格与备注，EPUB 分章阅读（含书内 CSS 与注音）
- 文件并排 / 行内差异对比，行级 + 词级高亮
- 文件夹递归对比，左右两栏按路径对齐，支持过滤、单文件与批量同步
- **Everything 式快速查找文件**：后台建立文件名索引，跨文件夹、跨磁盘即时搜索
- 文件、文件夹直接拖进窗口即可打开

界面为中文，只在本机运行。

---

## 运行方式

FileDock 只有一个运行时：**Tauri 2 桌面应用**。Rust 进程同时提供界面与 `/api` 接口，前端资源在编译期嵌入可执行文件，不依赖 Node.js，也不打包 Chromium，安装包约 4 MB。

```bash
npm install          # 首次，安装 Tauri CLI
npm run desktop      # 开发模式启动（需要 Rust 工具链）
npm run dist         # 打包 Windows 安装包
```

打包产物（`npm run dist` 会自动复制到 `dist/`）：

- `dist/FileDock_<版本>_x64-setup.exe`：安装版（NSIS，当前用户安装）
- `dist/FileDock.exe`：可直接复制的单文件免安装版

Windows 下也可以双击 `start.bat` 启动 `dist/` 里已打包的版本。

桌面版特性：

- 无系统标题栏，窗口按钮与拖拽区域由界面自带
- 关闭时检测未保存修改，确认后才退出
- 窗口大小 / 位置 / 最大化状态自动记住
- 单实例运行，重复启动会聚焦已打开的窗口
- 接管 `Ctrl+F` / `Ctrl+P` / `F5` 等快捷键，不弹出 WebView2 自带的浏览器查找栏
- 支持从资源管理器把文件或文件夹拖进窗口打开
- 界面静态资源与示例项目编译进可执行文件；示例项目首次运行释放到
  `%LOCALAPPDATA%\FileDock\demo`，可直接编辑
- 本地服务固定使用 `127.0.0.1:5278`（可用 `FILEDOCK_DESKTOP_PORT` 修改），
  只对应用自身窗口开放
- 首次启动会接管旧版 TwinPad 的窗口状态与索引缓存

## 快速查找文件（Everything 式）

按 **Ctrl + P**，或点击工具栏的「查找文件」。

1. 首次搜索某个范围时，FileDock 会在后台扫描并建立文件名索引；结果会随着扫描进度持续出现，
   列表会保持当前滚动位置，不会在新增结果时被拉回顶部。
2. 顶部下拉框可以切换搜索范围：
   - 当前文件夹
   - 主目录
   - 桌面 / 文档 / 下载
   - 各个磁盘（C:、D: 等）
3. 输入文件名、路径片段，支持空格分隔多个关键词，也支持 `*` / `?` 通配符：
   - `report 2026`
   - `*.json`
   - `src app`
4. 键盘操作：
   - `↑` / `↓` 选择
   - `Enter` 打开文件；选中文件夹时切换资源管理器根目录
   - `Shift + Enter` 在系统资源管理器中定位
   - `F5` 或「刷新索引」重新扫描当前范围
   - `Esc` 关闭

索引缓存保存在本机：

- Windows：`%LOCALAPPDATA%\FileDock\index\`
- 其他系统：`~/.cache/filedock-index/`

索引默认最多收录 **500,000** 项，可通过环境变量调整：

```powershell
$env:FILEDOCK_INDEX_MAX = "1000000"
.\dist\FileDock.exe
```

默认跳过 `.git`、`node_modules`、`__pycache__`、`$RECYCLE.BIN`、`System Volume Information`、`WinSxS` 等目录。文件内容修改会增量更新索引；外部程序造成的变更会在下次刷新或索引过期后重新扫描。

## 编辑器

- CodeMirror 5：语法高亮、括号匹配、自动补全括号、当前行高亮
- 代码折叠：点击行号右侧的折叠标记，或按 `Ctrl+Shift+[` / `Ctrl+Shift+]`，
  可折叠括号块、多行注释、XML/HTML 标签、Markdown 标题与缩进块；`Alt+Shift+0` 全部展开
- 多标签、未保存标记、可选自动保存、会话恢复
- 编码识别：UTF-8、UTF-8 BOM、UTF-16 LE/BE、GBK（读取）
- 换行符切换：LF / CRLF / CR
- 查找 / 替换：编辑器内嵌查找栏（VS Code 式布局），带查找 / 替换历史下拉、
  替换当前 / 全部替换按钮、上一个 / 下一个按钮与匹配计数；选项有忽略大小写、
  全字匹配、正则表达式、扩展转义（`\n` / `\r` / `\t` / `\xHH`）；
  输入时实时高亮全部匹配，`Enter` / `Shift+Enter` 跳转，`Esc` 关闭。
  替换当前会替换当前匹配并跳到下一处；没有选中匹配时会先查找下一处再替换
- 转到行、格式化 JSON、大小写转换、行操作
- 快速打开最近文件、命令面板
- 常见格式开箱即用：Markdown、JSON / JSONC、YAML、TOML、INI、HTML / XML、CSS / SCSS、
  JavaScript / TypeScript、Python、Go、Rust、SQL、Shell、PowerShell 等
- Markdown 预览：打开 `.md` 后点工具栏的眼睛按钮，或按 **Ctrl + Shift + V**，
  右侧实时渲染标题、列表、代码块、表格与引用
- JSON 预览：`.json` / `.jsonc` 可切换为高亮视图，并提示是否有效、对象键数量

## 图片查看

直接打开图片文件（或从资源管理器 / 快速查找中打开）即可进入图片标签页：

- 支持 PNG / APNG、JPEG、GIF、BMP、WebP、SVG、ICO、AVIF、TIFF
- 从资源管理器拖入图片即可打开；能取到路径时会加载同目录图片列表
- `←` / `→` 或工具栏箭头切换同目录下的上一张 / 下一张，标签页名称与路径同步更新
- 滚轮或 `+` / `-` 缩放，`0` 恢复适应窗口；缩放后可按住拖动平移，双击切换原始大小

## 文档预览

PDF、Word、表格、幻灯片与 EPUB 以只读方式打开，和图片一样占用一个标签页，支持拖入、最近文件与会话恢复。

- **PDF**：使用打包进程序的 pdf.js 离线渲染，逐页绘制。工具栏可上一页 / 下一页、缩小 / 适应宽度 / 放大，
  `Ctrl + 滚轮` 缩放，`PageUp` / `PageDown` 翻页，`0` 适应宽度；状态栏显示当前页 / 总页数
- **Word（.docx / .docm / .doc）**：解析正文结构，按标题层级、加粗 / 斜体 / 下划线、项目列表、表格与图片渲染，
  正文可直接选中复制
- **旧版 .doc（Word 97-2003）**：本机装有 Word 时，会先用 Word 转成 OOXML 再按 Word 规则渲染，
  标题、字体样式、表格与图片都能保留（转换结果按文件路径 / 大小 / 修改时间缓存在临时目录，二次打开不再启动 Word）；
  没有 Word 时退回提取段落文字（含中文），表格、图片与分栏不保留，页面顶部会给出提示
- **Excel（.xlsx / .xlsm）**：按工作表显示网格，带 A/B/C 列标与行号；识别合并单元格、加粗、居中对齐、
  字体颜色与单元格填充色（含主题色与 tint 深浅），深色底自动配白字；冻结窗格会固定对应的行与列。
  数字右对齐，日期、时间、百分比按 Excel 格式显示。多工作表用底部标签切换；超过 280 行时按可视窗口分段渲染，
  大表滚动不卡顿。公式不重新计算，显示文件里保存的缓存值；含公式的单元格右上角有小三角标记，悬停可查看
  `=SUM(A1:A2)` 这样的原始公式，自动填充产生的共享公式会标注「共享公式」并按偏移还原引用。
  条件格式支持色阶（2/3 色）、数据条与图标集（交通灯、箭头、旗帜、符号、评级等，按阈值分档）；
  普通图表按 SVG 重绘（柱状、条形、折线、面积与饼图，含标题、系列名与坐标轴）
- **旧版 Excel（.xls）**：通过 calamine 读取 BIFF 工作表内容，同样以表格视图展示；受格式限制，
  样式、公式与合并单元格不还原
- **CSV / TSV**：同样以表格视图打开，自动识别分隔符（逗号 / 制表符 / 分号）、引号转义与 UTF-8 / UTF-16 / GBK 编码；
  右侧对齐纯数字。标签页右键可「以文本方式打开」回到编辑器。宽度与行数较大时只渲染可视行
- **PowerPoint（.pptx / .pptm）**：左侧为页面缩略列表，右侧按幻灯片真实比例还原形状位置与尺寸，
  套用主题色（`accent1` 等）与文字颜色、字号、加粗 / 斜体 / 下划线、形状填充、表格与图片；
  占位符若未自带坐标，会按版式（slideLayout）与母版（slideMaster）的占位框定位；
  组合形状按 `grpSp` 的 `chOff` / `chExt` 变换换算到页面坐标（支持多级嵌套），无文字的纯填充形状也会画出；
  形状按 `prstGeom` 绘制圆角矩形、椭圆、箭头、菱形、五/六边形、流程图形等，`rot` 旋转（含组合旋转）与
  `outerShdw` 外阴影也会还原。
  演讲者备注显示在工具栏下方。`PageUp` / `PageDown` 或工具栏箭头翻页。动画与 SmartArt 不做还原
- **EPUB**：按书脊顺序分章阅读，顶部显示书名与作者（书名与作者中的 `&` 等字符会正确显示），工具栏下拉框可直接跳章；
  还原标题、段落、列表、引用、代码块、行内加粗 / 斜体 / 下划线 / 删除线 / 链接、表格、插图与 `<ruby>` 注音。
  书内 CSS 会加作用域后套用（只影响阅读区），不做分页
- 单个文档上限 **64MB**；内容只在本机解析，不上传

为避免大文件拖垮界面，解析时有硬性上限：表格最多 12 个工作表、5000 行 × 200 列（合计 6 万个单元格），
幻灯片最多 200 页，EPUB 最多 300 章；超出部分会截断并在视图顶部提示。PPTX 中单张超过 8MB 的图片会跳过并提示。

PDF 渲染资源位于 `public/vendor/pdfjs/`（含中日韩字符映射），随可执行文件内嵌，首次运行不需要联网。

## 文件与文件夹对比

- 文件对比：并排或行内视图，逐行 / 逐词差异
- 可忽略大小写、空白、空行
- 文件夹对比：左右两栏按相对路径对齐，中间显示状态；支持快速模式（大小 + 时间）与内容哈希模式
- 状态筛选：相同 / 修改 / 仅左 / 仅右
- 单文件复制、整批同步、在编辑器中打开左右版本
- 支持 include / exclude 通配符

## 快捷键

| 操作 | 快捷键 |
| --- | --- |
| 新建文件 | Ctrl + N |
| 打开文件 / 文件夹 | Ctrl + O / Ctrl + Shift + O |
| 保存 / 另存为 | Ctrl + S / Ctrl + Shift + S |
| 快速查找文件 | Ctrl + P |
| 命令面板 | Ctrl + Shift + P |
| 当前文件查找 / 替换 | Ctrl + F / Ctrl + H |
| 文件夹内容搜索 | Ctrl + Shift + F |
| 比较文件 / 文件夹 | Ctrl + Alt + C / Ctrl + Alt + D |
| 下一个 / 上一个差异 | Alt + ↓ / Alt + ↑ |
| 显示 / 隐藏侧边栏 | Ctrl + B |
| 预览 Markdown / JSON | Ctrl + Shift + V |
| 折叠 / 展开当前块 | Ctrl + Shift + [ / Ctrl + Shift + ] |
| 全部展开 | Alt + Shift + 0 |
| 上一张 / 下一张图片 | ← / →（图片标签页） |
| 图片缩小 / 放大 / 适应窗口 | - / + / 0（图片标签页） |
| 文档翻页 / 缩放 | PageUp / PageDown，- / + / 0（PDF、幻灯片、EPUB） |
| 设置 / 快捷键帮助 | Ctrl + , / F1 |

## 安全说明

- 服务只监听 `127.0.0.1`，并校验 Host 与 `x-app-token`。
- 每次启动生成随机访问令牌，页面通过 `x-app-token` 调用本地 API。
- 桌面版窗口只加载本机地址；文件操作只在本机进行，不上传任何内容。
- 删除为永久删除（不进入回收站），界面会有确认。
- 可通过 `FILEDOCK_ROOT` 限制可访问的根目录：

```powershell
$env:FILEDOCK_ROOT = "D:\Projects"
.\dist\FileDock.exe
```

## 项目结构

```text
Cargo.toml                Rust 依赖与 release 体积配置
build.rs                  声明监听 public/ 与 demo/，前端改动触发重新内嵌
tauri.conf.json           NSIS / WebView2 / 图标配置
src/main.rs               Tauri 启动、单实例、本地服务线程
src/api.rs                axum 路由、19 个 /api 接口、静态资源与令牌校验
src/doc.rs                Word 文档解析：docx（OOXML zip）与 doc（Word 97 二进制）
src/pack.rs               共用工具：zip 读取、关系表、相对路径解析、base64、XML 属性
src/sheet.rs              Excel（xlsx / xls）与 CSV / TSV 表格解析
src/deck.rs               PowerPoint（pptx）大纲、表格与图片解析
src/epub.rs               EPUB：container / OPF / spine 与 XHTML 转内容块
src/fsutil.rs             路径解析、编码读写、遍历、搜索、替换、目录 diff
src/index.rs              Everything 式文件名索引（后台构建 + gzip 缓存）
src/window.rs             无边框窗口、窗口状态、关闭确认、原生拖放事件
src/assets.rs             内嵌前端静态资源与示例项目释放
icons/                    应用图标（由 `npx tauri icon` 生成）
capabilities/             Tauri 权限配置
gen/                      Tauri 生成的配置 schema（可忽略）
web/                      内嵌占位页（窗口实际加载本地服务）
build/icon.png            应用图标源文件（由 scripts/make-icon.mjs 生成）
dist/                     打包产物（安装包与免安装 exe）
public/
  index.html              界面骨架
  css/app.css             主题与全部样式
  js/app.js               主控制器、菜单、命令、快速查找 UI
  js/bridge.js            桌面窗口 / 拖放桥（仅桌面版生效）
  js/editor.js            CodeMirror 封装、语法与折叠配置
  js/image.js             图片查看器：加载、缩放、同目录切换
  js/document.js          文档查看器：PDF / Word / 表格 / 幻灯片 / EPUB
  js/compare.js           文件 / 文件夹对比视图
  js/explorer.js          资源树与文件操作
  js/diff.js              行级 / 词级 diff
  js/preview.js           Markdown 渲染与 JSON 高亮视图
  js/ui.js                DOM、弹窗、选择器、提示
  js/api.js               带令牌的 API 客户端
  vendor/codemirror/      CodeMirror 5
demo/left, demo/right      示例对比项目
scripts/                  资源下载 / 图标生成脚本
scripts/fetch-pdfjs.mjs   下载 pdf.js 渲染资源
```

## 开发

```bash
npm run desktop      # Tauri 桌面模式（Rust + WebView2）
npm run dist         # 生成 Windows 安装包（产物在 dist/）
npm run check        # cargo check，快速检查 Rust 代码
npm run vendor       # 重新下载 CodeMirror 资源
npm run pdfjs        # 重新下载 pdf.js 渲染资源
npm run icons        # 生成 Lucide 图标模块
npm run app-icon     # 重新生成 build/icon.png
```

`public/` 与 `demo/` 在编译期嵌入可执行文件：修改后重新运行 `npm run desktop`
会重新编译（`build.rs` 已声明监听这两个目录）。修改 Rust 代码时 Tauri
会自动重新编译。发布前可用 `npm run check` 做快速检查。
