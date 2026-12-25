# 自用 fork 说明

这是 [wezterm/wezterm](https://github.com/wezterm/wezterm) 的自用 fork，在 Windows 和 Linux 上构建、自己使用。

## 分支

| 分支 | 用途 |
|---|---|
| `main` | 上游 `main` 的纯镜像，只做快进，不放任何自己的提交 |
| `patched` | 自用分支 = `main` + 下面的补丁，每个补丁一个独立提交 |

本地 remote：`origin` 是本 fork，`upstream` 是官方仓库（push URL 设成了 `DISABLED`，防止误推）。

## 补丁清单

| 提交主题 | 来源 | 上游状态 | 何时可以删 |
|---|---|---|---|
| windows: resolve the published gui socket name against the runtime dir | cherry-pick 自 [#8181](https://github.com/wezterm/wezterm/pull/8181)（作者 Yoshiyuki Kumon） | 未合并；同类 PR 还有 #7896、#8201 | 上游合并任一修复 [#4456](https://github.com/wezterm/wezterm/issues/4456) 的 PR 之后 |
| windows: only notify the IME when the cursor rect actually changes<br>windows: reset the cached IME cursor rect on focus/context/composition start | cherry-pick 自 [#8166](https://github.com/wezterm/wezterm/pull/8166)（作者 Yoshiyuki Kumon） | 未合并 | 上游合并 #8166 之后 |
| wayland: drop closed windows and share the wgpu instance | 移植自 [#8206](https://github.com/wezterm/wezterm/pull/8206)（作者 Zakk）+ 空查找与背景模糊清理加固 | 未合并 | 上游合并 #8206 之后 |
| gui: prune stale gui-sock files when the GUI starts | 自用 | — | 上游在 GUI 启动路径也清理死 socket 后可删 |
| windows: add a config-driven quake dropdown mode | 自用 | — | 上游提供等价的全局热键/quake 模式后可删 |
| windows: toggle quake bounds from the native fullscreen action | 自用 | — | 上游提供等价的 quake 模式后可删 |
| gui: add an opt-in uniform fancy tab bar width | 自用 | — | 上游提供等价的标签栏布局选项后可删 |
| gui: make the fancy tab bar border width configurable | 自用 | — | 上游提供等价的标签栏边框宽度选项后可删 |
| gui: ring tabs whose panes are waiting for input | 自用 | — | 上游提供按 user var 高亮标签栏边框的能力后可删 |
| term: map OSC 7501 program status to the `agent_state` badge | 自用 | — | 上游解析 OSC 7501 后可删 |
| gui: outline the active tab and light up waiting tabs | 自用 | — | 上游提供活动 tab 门框/标签栏分隔线与按状态高亮的能力后可删 |
| gui: color the tab bar separator with the active tab's accent | 自用 | — | 同上（依赖上一条） |
| gui: draw macOS-style traffic light window buttons | 自用 | — | 上游在非 macOS 平台支持 `integrated_title_button_style = "MacOsNative"` 时可删 |
| gui: hover symbols on traffic lights, hover-only close buttons, waiting separator | 自用 | — | 依赖上面两条；上游提供悬停显示关闭按钮的选项后可删其中对应部分 |
| cli: report tab/window indices and focus the owning GUI window | 自用 | — | 上游的 `list` 输出索引且 `activate-*` 会前台化窗口后可删 |
| mux: place new tabs after the active tab (`new_tab_position`) | 自用 | — | 上游实现新 tab 位置配置（[#909](https://github.com/wezterm/wezterm/issues/909)）后可删 |
| mux: generic workspace save/restore and agent user vars | 自用 | — | 上游提供等价的 session persistence/CLI 后可删 |
| mux: persist per-tab split layouts (session v2) | 自用 | — | 上游提供等价的分屏持久化后可删；与上一行一起删 |
| mux: restore agent commands from agent.restore_argv | 自用 | — | 与上一行一起删；替代已废弃的 `agent.resume_args` 追加语义，`agent.*` 由宿主保留 |
| mux: stagger agent restores and re-seed agy user vars | 自用 | — | 与上一行一起删；错峰拉起 `agent.restore_argv` pane，并在恢复 `agy` pane 时回填持久 `agent.*` 元数据 |
| gui: foreground only explicit window activations | 自用 | — | 上游 `activate-*` 默认遮挡窗口的前台化行为等价后可删 |
| gui: expose tab budgets, mergeable overrides, CWD links and status coalescing | 自用 | — | 上游提供等价 API 后可删 |
| gui: accent hyperlinks by URI prefix | 自用 | — | 上游提供常显链接样式或等价配置后可删 |
| gui: keep the last glyph when paint rounding overshoots the text box | 自用（可提交上游） | — | 上游修正 box model 测量/绘制的 f32 累加不一致后可删 |
| gui: hide the scrollbar on the alternate screen | 自用 | — | 上游在 alt screen 自动隐藏滚动条后可删 |
| gui: activate the source pane from desktop notifications on Linux | 自用 | — | 上游点击 OSC 9 / OSC 777 通知可返回源 pane 并激活 Wayland 窗口后可删 |
| gui: drag tabs horizontally to reorder within a window | 自用 | — | 上游实现标签栏拖拽排序（[#549](https://github.com/wezterm/wezterm/issues/549)）后可删 |
| build: watch HEAD, commondir refs and packed-refs in wezterm-version | 自用（可提交上游） | — | 上游修复 `wezterm-version/build.rs` 在 linked worktree / packed-refs 下的 `rerun-if-changed` 后可删 |
| escape-parser: accept omitted params with ';' in DECSTBM and DECSLRM | 自用（可提交上游） | — | 上游支持 `CSI ; r` / `CSI a ; r` 与 `CSI ; s` / `CSI a ; s` 后可删 |
| mux/gui: 3-zone pinned/shelved tabs, hover tooltip, and single-instance pin leases | 自用 | — | 上游提供等价的固定/搁置标签分区、悬浮详情卡片与持久租约恢复后可删 |
| mux/gui: Chrome-style closed-tab/window LIFO recovery stack and crash auto-snapshot | 自用 | — | 上游提供跨重启关闭标签/窗口历史恢复栈与崩溃自动快照后可删 |
| mux/gui: Chrome-style collapsible tab groups in Normal zone | 自用 | — | 上游提供等价的可折叠彩色标签组、组拖拽、整组关闭恢复与跨窗热迁移后可删 |

box model 末字丢失：`compute_element` 只保留放得下的字形，内容框宽度 = 这些字形 advance 从 0 累加的和；`render_element` 再从内容框（平移后的）原点逐个累加同一组 advance，并用严格的 `pos_x + advance > max_x` 截断。两次 f32 累加顺序不同，advance 不是 1/64 整数倍时（彩色 emoji 被缩放进格子，例如 LXGW 缺 `✳` 时回退到 Noto Color Emoji），最后一个字形会超出 1 ulp，被整个丢掉。表现为标签栏标题末字（如 `✳ 服务状态` 显示成 `✳ 服务状`）偶发消失，没有省略号，并随 tab 的 x 坐标变化时有时无。绘制阶段只会拿到测量阶段已接受的格子，所以这条比较只用于防漂移；补丁改为允许 0.5px 余量（`paint_overflows`，单测 `paint_overflow_tests` 用 144 DPI 下 `✳ 服务状态` 量级的 advance 复现了旧比较丢字）。

DECSTBM/DECSLRM 省略参数解析：`charmbracelet/x/ansi` 的 `SetTopBottomMargins(0, 0)`（被 Bubbletea v2 / `ultraviolet` / `agy` 用于在局部滚动优化后重置滚动区）会发出 `CSI ; r`（`\x1b[;r`），在 `vtparse` 中产生单个 `[CsiParam::P(b';')]`；上游 `decstbm` 与 `decslrm` 漏掉了 `[CsiParam::P(b';')]` 和 `[p, CsiParam::P(b';')]` 分支，导致 `\x1b[;r` 被丢弃、滚动区永久卡在旧范围、上方行冻结且后续输出不再进入 scrollback。补丁补齐这两个分支，并让 `decslrm` 的右边界 0 值按 VT510 语义使用最大默认值（与 `decstbm` 一致）。

#4456 的影响：Windows 上 GUI 只把 `gui-sock-<pid>` 这个文件名发布到共享内存，新启动的 `wezterm-gui` 和 `wezterm cli` 按自己的工作目录去解析，于是任务栏、开始菜单、右键菜单每次启动都会新开一个进程（每个进程有几百 MB 的基础开销），在 WezTerm 外运行 `wezterm cli` 也会连不上。

自用清理补丁：GUI 正常退出会在 `listener.run()` 返回后删除自己的 `gui-sock-<pid>`（`wezterm-gui/src/main.rs`），但崩溃、强杀和隔离测试实例都不走这条路径；这些标记文件放在 `~/.local/share/wezterm`，重启电脑也不会清。上游只在自动更新路径调用 `discover_gui_socks()`，日常启动不调用，死文件会一直留着。补丁在 `async_run_terminal_gui` 开头调用一次 `discover_gui_socks()`；该函数只删除明确返回不存在或拒绝连接、且超过 1 秒的 socket；权限错误、超时或队列繁忙均保留。Unix 探测最多等待 50 ms，避免已有监听队列拥塞时阻塞 GUI 启动；Windows 沿用其原生 socket 连接方式。正在启动的实例不受影响。同一个启动路径还会删除目标已不存在的 `agent.*` 符号链接（SSH agent 转发按 pane 创建一个，崩溃/强杀后留下断链）；有效链接和普通文件不动。旧命名 `sock` 不在清理范围。

#8166 的影响：Windows 上 `TermWindow::update_text_cursor` 在每帧绘制时都调用 `ImmSetCandidateWindow`（Builtin preedit）或 `ImmSetCompositionWindow`（System preedit），而 IME 每次收到调用都会销毁并重建候选窗，于是组合输入时候选窗每敲一键闪一次（Google 日语输入法、微软 IME、Rime/Weasel 都如此；Claude Code、Codex CLI 这类高频重绘的 TUI 更明显）。补丁缓存上次成功上报给 IME 的光标矩形，位置不变就跳过调用；在 `WM_SETFOCUS`、`WM_IME_SETCONTEXT`、`WM_IME_STARTCOMPOSITION`、`WM_IME_ENDCOMPOSITION` 以及尺寸或配置变化时清缓存，保证重新获得焦点、每次组合开始时至少重新上报一次。

#8206 的影响：Wayland 上 `WaylandWindowInner::close()` 原先只 `self.window.take()` 销毁了 `wl_surface`，从未把窗口从 `WaylandState.windows` 与 `surface_to_pending` 移除，也不释放 `gl_state` / `wegl_surface`（从未调用 `eglDestroySurface`）。一方面每个关闭的窗口都泄漏整套 EGL/GPU 上下文与显存；另一方面在 NVIDIA 595 的 `egl-wayland2` 下，当 `libwayland-client` 把刚释放的 `wl_surface` object ID 复用给新窗口时，`eplWlCreateWindowSurface` 检测到未销毁的旧 `EGLSurface` 仍挂着同一 ID，会对全部 `EGLConfig` 返回 `EGL_BAD_ALLOC`，导致新窗口间歇性打不开。补丁在 `WaylandWindow::close()` 移除两张表中的条目，并通过 `WaylandWindowInner::drop` 按 `events` → `wegl_surface` → `gl_state` → `ext_background_effect_surface` 顺序先于 `wl_surface` 释放资源，同时把 WebGpu 的 `wgpu::Instance` 改为进程内共享（避免 NVIDIA/Wayland 关窗销毁独立 instance 时令其余窗口崩溃），并把 `pointer_window_frame`、`handle_window_event` 和 `HasWindowHandle` 对已移除窗口的查找改为安全跳过/返回错误。

alt screen 滚动条：WezTerm 在 `enable_scroll_bar` 打开时始终绘制右侧滚动条，包括 alternate screen；但 alternate screen 不保留 scrollback（`term/src/screen.rs` 的 `scrollback_size()` 对 alt screen 返回 0），滑块高度等于整条轨道，拖动没有可移动行程，表现为一条拖不动的色条。Claude Code 的 fullscreen 渲染器（`tui: fullscreen`）、`vim`、`less` 等全屏程序都在 alternate screen 中。补丁在 `wezterm-gui/src/termwindow/render/pane.rs` 的绘制条件里加上 `!pane.is_alt_screen_active()`，alt screen 下不绘制滚动条，也不注册 `ScrollThumb`/`AboveScrollThumb`/`BelowScrollThumb` 命中区；右侧 `window_padding` 保留，字符网格宽度不变，退出全屏程序后滚动条恢复。

## Quake 下拉模式（自用）

`config.quake` 让一个专用 WezTerm 实例作为 Guake 式下拉终端：窗口在登录时隐藏启动，注册全局热键（例如 F3），按热键在“隐藏”和“工作区顶部矩形”之间切换；支持置顶、失焦收起、关闭即隐藏。实现位于 `window/src/os/windows/quake.rs`，使用 `RegisterHotKey` + `WM_HOTKEY`，窗口样式设为 `WS_EX_TOOLWINDOW`，因此不出现在任务栏或 Alt+Tab。

用 `--config-file` 指定 `quake.lua`，以 `start --class <专用类名> --quake-instance` 确保该类只有一个 Quake 窗口。开始菜单再加 `--quake-show`，显示已有窗口或在首次启动后显示。普通窗口按 class 协调冷启动，后续启动等到首个实例发布 socket。Quake 按专用类名协调，等到原生窗口就绪。`quake.lua` 使用 `config.quake`、`window_decorations = "NONE"` 和 `tab_bar_at_bottom = true`。热键注册失败时窗口回落为可见状态。有热键时 `WM_CLOSE` 收起窗口，显式退出使用 `QuitApplication`。`ToggleFullScreen` 在下拉矩形与整个显示器之间切换，全屏时保持置顶且失焦不自动收起（仍可按 F3 收起/呼出，退出全屏后恢复失焦收起）。

`config.tab_bar_uniform_width = true` 让 fancy 标签栏的每个 tab 等宽。预算从扣除系统边框的客户区宽度出发，状态文字、窗口按钮和 `+` 各用统一的布局尺寸。`tab_bar_side_reserve_ratio`（默认 0.6）控制状态文字使用的宽度，`1.0` 保留完整状态文字。

`config.tab_bar_tab_border_width` 控制 fancy 标签栏每个 tab 的四边边框宽度，默认 `1px`（与上游一致），支持 `"2px"`、`"1.5pt"` 等 Dimension 写法，`pt` 会按显示 DPI 缩放。上游只有非活动 tab 的右边框可见（颜色取 `colors.tab_bar.inactive_tab_edge`），其余三边使用 tab 自身背景色；调大后该分隔线随之加粗。hover 时这条边线现在也会保留，颜色改用此前已定义但从未被渲染读取的 `colors.tab_bar.inactive_tab_edge_hover`。改宽度只需改配置，不需要重新编译。

`colors.tab_bar.waiting_tab_edge`（默认 `#ff9500`）让任意 pane 的 `agent_state` user var 为 `waiting`（可带 `:epoch` 后缀）的 tab 显示一圈细边框（线宽同 `tab_bar_tab_border_width`）；远离终端内容的一侧（顶部标签栏为上边）在两个圆角之间加一条约 3 逻辑像素的指示灯条，框外再画最多 3 层逐渐变淡的光晕（不透明度 0.5/0.26/0.12，每层约 1 逻辑像素，层数受 tab 与标签栏边缘之间的空间限制）。灯条和光晕的颜色由 `colors.tab_bar.waiting_tab_glow` 控制，默认与 `waiting_tab_edge` 相同。活动、非活动和 hover 三种状态都生效，`running`/`done`/`error` 不触发。判定与 Lua 徽章一致：遍历 mux tab 的真实 pane（`iter_panes_ignoring_zoom`，忽略 zoom 和 GUI overlay），任一 waiting 即高亮。状态变化会进入 `TabEntry` 并参与缓存比较，user var 更新后立即触发重绘。`config.tab_bar_waiting_ttl_seconds`（默认 0，关闭，保持上游行为）开启后，带 `:epoch` 的 waiting 值超过该秒数即不再点亮等待环；不带 epoch 的值不受影响。TTL 到期本身没有事件：每次重建标题时会记下最早的到期时刻（墙钟 `SystemTime`，不随重建漂移），最早的截止时刻变化时替换该窗口的独立定时器。无效时间戳会被忽略，到期时重新构建标签栏。这条路径不经过只在窗口聚焦时运行的动画帧调度，因此未聚焦（包括后台）的窗口也会按时熄灭；聚焦只会额外触发一次普通重建。

OSC 7501（Codex CLI 的上报协议，`state=<idle|working|blocked|done|error>:app=codex`，可带 `kind=` 与对话框作用域的 `id=`）在 term 层解析后写入同一个 `agent_state` user var：`working` → `running`（不带时间戳，长回合不会过期）、`blocked` → `waiting:<epoch>`、`done`/`error` → 对应状态加时间戳，`idle`/`clear` → 清除。未知状态直接忽略，不覆盖已有徽章；`state=clear:id=...` 会清除对话框作用域的状态。这样 Codex 的标签徽章、右侧计数和等待环与 Claude/agy 走同一套渲染，不依赖 hook 或标题文本。

`colors.tab_bar.active_tab_edge`（默认不设置，即保持上游外观）设置后，标签栏靠近终端内容的一侧画一条贯穿整个窗口的分隔线，并在活动 tab 处折成左、上、右三边的门框（Chrome 式）；底边断开，活动 tab 与内容区连在一起。活动 tab 同时处于 waiting 时，门框和整条分隔线都改用 `waiting_tab_edge` 的颜色（分隔线跟着门框变色，外张弧处没有色差），并加上灯条和光晕。门框两侧与分隔线相接处向外张开（Chrome 式）：tab 外侧各放一个边长为「半径 + 线宽」的方块，里面画一段等宽描边的四分之一圆环，圆心在 tab 外侧、远离内容的一角，分隔线的内沿沿弧线上弯，接到门柱外沿；分隔线和门柱都在切点截断。半径为标题字体格高的 0.3 倍，按线宽描边，不画任何背景色块，所以压在相邻 tab 的底角上也不会留下缺口。方块放不进标签栏的一侧（贴窗口边的 tab）退回直角。早先两版失败的做法：把 tab 自身底角切圆（方向反了）；用强调色方块叠一个标签栏背景色的四分之一圆挖空（圆心放错，只剩发丝，还在 tab 缝隙留下深色缺口）。`tab_bar_at_bottom = true` 时上下镜像。

分隔线和门框的颜色可以按 tab 指定：`format-tab-title` 返回值中，U+001D 标记处生效的前景色就是该 tab 的强调色，写法为 `{ Foreground = { Color = '#rrggbb' } }, { Text = '\x1d' }`。标记本身会被剥掉，不占列宽，只有显式 RGB 颜色才算。tab 处于活动状态时，用它的强调色画整条分隔线和门框，所以切换 tab 时边界线跟着换色。没有声明强调色时，用 `active_tab_edge`。活动且 waiting 的 tab，门框仍为橙色，分隔线仍用强调色。强调色随 `TabEntry` 参与缓存比较，变化后立即重绘。`config.tab_bar_active_edge_width`（Dimension，默认 0，表示跟随 `tab_bar_tab_border_width`）单独设置分隔线和门框的线宽，可以比 tab 之间的分隔线和等待环更粗；`pt` 随 DPI 缩放。

这些线条都画在 zindex 20 的叠加层上（标签栏之上、模态浮层之下），不参与布局，`tab_bar_uniform_width` 的几何不变。tab 元素自身的边框保持填充色：box model 的圆角是用边框色填充的实心四分之一圆，边框一旦换色，圆角就会变成色块。所以门框和等待环的圆角不改边框色，而是叠两层实心四分之一圆：外层是线条色，内层是 tab 当前的填充色（悬停时取悬停色），同圆心、半径小一个线宽。圆角 glyph 的圆心在靠 tab 内侧的那个角（`TOP_LEFT_ROUNDED_CORNER` 在右下），内层方块必须锚在这个角上；锚错到外侧角时内层圆会把外层弧整个盖住，圆角看起来成了一个台阶缺口（`decoration_tests` 里断言了 glyph 圆心）。两条边缘都是抗锯齿填充，弧线和直线的粗细、亮度一致。1px 的描边弧线在实测中又淡又断，所以不用。填充色不是纯色时退回描边。光晕的弧线是半透明的，仍然用描边。tab 圆角改为宽高相同的像素半径（标题字体格高的 0.4 倍）：上游用 0.5 格宽 × 0.5 格高，格子高于宽，实际是椭圆，描边后看起来像斜切。几何计算在纯函数 `tab_bar_decorations` 中完成，单测位于 `fancy_tab_bar.rs` 的 `decoration_tests`。

`format-tab-title` 的第 6 个参数 `max_width` 在均宽模式下使用标签的实际标题预算。布局扣除内边距、边框、关闭按钮的完整宽度和右浮动后缀，再按标题列宽换算。U+001E 分隔索引/徽章与标题。链接的原始 URI 会直接交给 `open-uri`，相对文件链接可由该回调根据 pane 的工作目录解析。

`window:update_config_overrides(values, keys_to_clear)` 原子清除指定键并应用新值。单键设置和清除接口也会跳过无变化的操作。状态更新按 `status_update_interval` 自行调度，Lua 的 `update-status` 与 `update-right-status` 回调可以只读观察。

uniform 模式下 tab 的 hover 判定也改用像素：按同样的份额累计每个 tab 的像素区间，用鼠标在标签栏内的原始像素坐标比较（非 uniform 仍按标题列数）。短标题 tab 右侧的空白因此也能正确触发 hover 配色。

`format-tab-title` 的返回值可以用 U+001F 分成左右两段：右段作为右浮动元素渲染在关闭按钮左侧。比例字体下标题文字的实际 advance 小于单元格预算，靠空格/EM SPACE 填充无法精确对齐；右浮动后缀不依赖字体宽度。

左右片段共享分隔符处的前景色、背景色和文字属性；后缀中的显式 reset 仍恢复默认样式。没有注册 `format-tab-title` 时直接走内置标题路径，不创建 Lua 配置快照。异步字体回退完成后会同时失效标签/状态栏字形及宽度预算，避免中文或 emoji 标题持续使用旧字形。

`config.integrated_title_button_style = "MacOsNative"` 原本只在 macOS 生效（按钮由系统绘制），现在任何平台都接受该值：macOS 仍由系统绘制，其他平台由 fork 自绘三个圆点（关=红 `#ff5f57`、最小化=黄 `#febc2e`、最大化=绿 `#28c840`），顺序按 `integrated_title_buttons`，位置按 `integrated_title_button_alignment`（默认右侧），悬停时同色相略提亮，并在圆点中央画出 macOS 式的深色符号（最小化 −、最大化 +、关闭 ×，墨色取各自色相的暗色），只看颜色认不出功能时可以悬停确认。符号通过 box model 新增的 `hover_overlay` 绘制：Poly 元素悬停时在同一位置叠画第二个 glyph。圆点直径约为标题字体格高的 0.7 倍（本机约 19px，接近 macOS 的 12pt 圆点），间距为直径的 0.4 倍，三个合计约 95px，仍明显窄于 Windows 字形按钮（每个约 46px，合计约 140px），右侧状态栏因此多出约 45px。fancy 标签栏按实际像素宽度为它们预留空间（`reserved_side_width`），均分 tab 不会压到按钮下面。`window_buttons_at_left` 的「macOS 按钮总在左边」逻辑、以及标签栏最左侧为原生按钮预留的边距，都只对真正的 macOS 且标签栏在顶部（`tab_bar_at_bottom = false`、非全屏）时生效；非 macOS 或 macOS 底部标签栏不再无谓地把 tab 往右推。

`tab_bar_close_button_on_hover = true` 时，非活动 tab 在悬停时显示关闭按钮，活动 tab 常显。绘制和命中区域都裁剪在标签之内，空间不足时一起隐藏。

标签栏窗口内拖拽排序：左键按住 tab 水平拖动超过阈值（5 逻辑像素，按 DPI 缩放）后进入拖拽，按 `TabId` 追踪被拖标签并把光标切为 `Grabbing`；拖出窗口边缘时只要左键仍按住就保持拖拽（便于 `tab_bar_at_bottom = true` 时向下微偏不断开），释放左键落位，按 `Esc` 取消并恢复到原始槽位，窗口失焦或失去左键状态时自动清理。拖拽期间屏蔽关闭按钮、相邻 tab / 窗口按钮的 hover 高亮、中右键误触与滚轮切 tab。换位判定在右移时比较被拖标签右沿与右侧邻居的中点、左移时比较左沿与左侧邻居的中点，无论等宽还是非等宽标签两侧共享同一边界，避免换位后抖动，并支持快速甩动一次跨越多个槽位。fancy 标签栏下被拖标签在渲染时横向平移（限制在标签区间内，不压过状态栏、`+` 或窗口按钮）并抬升到 zindex 22–23（越过相邻 tab 和 `DECORATION_ZINDEX = 20` 的等待环），`tab_bar_decorations_layered` 把被拖标签自身的活动门框、外张弧、等待光晕与灯条放到 `DRAGGED_DECORATION_ZINDEX = 25`，分隔线留在 20 层随视觉位置无缝断开；retro 标签栏同步支持实时换位。纯 GUI 层改动，不涉及 mux/codec，不需要升 `CODEC_VERSION`。单测位于 `mouseevent.rs` 的 `tab_drag_tests` 与 `fancy_tab_bar.rs` 的 `decoration_tests`。

`wezterm cli list` 增加 `tab_index`、`window_index`、`is_active_tab`（表格末尾的 `ACTIVE` 列）；新增 `wezterm cli activate-window --window-id <WINID>`，通过 `SetFocusedPane` 切到该窗口的活动 tab 并前台化。`ListPanesResponse` 增加了 `active_tab_ids` 字段，因此 `CODEC_VERSION` 升到 47；升级后需要重启所有 GUI 进程，避免新旧 codec 混用。

该功能仅 Windows 有实现；上游目前没有全局热键/quake 模式。补丁同时在 `window/Cargo.toml` 显式声明了 `winapi/shellapi` feature：窗口代码原本就使用 `DragAcceptFiles`，此前只是靠其他 crate 的 feature 合并才编过，单独构建 `window` crate 会失败。

## hyperlink accent（自用）

上游只在鼠标悬停链接时画下划线，平时链接和普通文本没有区别。`config.hyperlink_accent_rules` 让 URI 以前缀匹配的链接在空闲时也保持强调样式：`prefix` 是字面前缀（区分大小写，空串不匹配），`underline`（默认 `true`）在链接自身没有下划线时补一条单下划线，`foreground` 设置文字颜色并兼作默认下划线颜色（程序显式设了 `underline_color` 时保留程序的值）。第一条命中的规则生效。规则对 `hyperlink_rules` 生成的隐式链接和程序输出的 OSC 8 链接都有效；渲染在 `wezterm-gui/src/termwindow/render/screen_line.rs` 的 cluster 样式计算里完成，`ClusterStyleCache` 把 accent 状态纳入缓存键，避免相邻同属性 cluster 复用错误样式。这项改动不涉及 mux/codec，不需要升 `CODEC_VERSION`。

## Linux 桌面通知

OSC 9 / OSC 777 的点击动作通过一个 D-Bus 工作线程和一条连接分发，通知服务更换 owner 时清除旧回调。点击后切换到来源 pane，必要时取消该标签的 zoom。在 Wayland 上使用通知服务提供的 activation token 请求前台激活，缺少 token 时仍切换来源 pane。

等待 `Notify` 回复时也持续消费总线信号，避免通知突发填满队列后堵住回复。回复前到达的 token、点击和关闭按来源及通知 ID 暂存，缓存有数量上限；关闭顺序与服务 owner 变更仍会阻止过期动作。

## 通用工作区持久化（自用）

`mux` 新增通用 `SessionState`，保存窗口/tab/活动 tab、每个 tab 的 pane 列表与分屏树（方向、两侧尺寸）、活动 pane、zoom 状态、每个 pane 的 cwd、原始 spawn argv、标题和 user vars；不保存颜色、标题栏样式或窗口几何。新增 CLI：

```text
wezterm cli save-workspace [--path FILE]
wezterm cli restore-workspace --path FILE [--window-id ID] [--replace]
wezterm cli close-agent-sessions [--timeout-seconds N] [--force]
wezterm cli set-user-var [--pane-id ID] --var NAME=VALUE [--var ...] [--unset NAME ...]
wezterm cli set-user-var [--pane-id ID] --name NAME [--value VALUE | --unset]
```

`--path` 相对于 CLI 的当前目录。`--replace` 通过保存文件里的首个窗口恢复到显式或唯一目标窗口。若目标中的任一 tab 或 pane 恢复失败，保留原 tab，清理新增的目标 tab。其他保存窗口独立恢复。成功替换时恢复目标的 workspace 名字，并优先激活保存时正在使用的 workspace。存在多个窗口时，`--replace` 需要 `--window-id`。

CLI 在发送前解析相对路径，包括 Windows 的 `C:session.json` 盘符相对路径。协议仅支持 UTF-8 路径：无法无损表示的路径会明确报错；无法获取 CLI 工作目录时也不会把相对路径交给 mux 重新解释。`set-user-var` 的旧式 `--name/--value` 与批量 `--var` 不可混用，裸 `--unset` 仅配合 `--name`，无效组合在发送更新前拒绝。

会话文件 v3 保存每个标签的分屏树、前序 pane 列表、当前 pane 和 zoom，并记录原始 domain 与应用 domain 包装前的启动命令。目标尺寸改变时按比例计算分屏并限制在两侧可用格数内。分别报告失败的 tab 和 pane。旧 v1/v2 文件仍可读取，已包装的旧命令按原样启动，避免重复套用 ExecDomain 或 WSL。

Agent 集成通过通用 user vars 完成：`agent.name`（如 `agy`）、`agent.restore_argv`（JSON argv，**整条替换** pane 的启动命令）、`agent.shutdown`（非空表示参与优雅关闭）、`agent.session_id`（诊断用）。mux/CLI 不包含 Claude 专用字段。agy 没有 SessionEnd hook，正常退出后其 `agent.*` 不会被清除：`save-workspace` 遇到 `agent.name=agy` 而 pane 前台进程已不是 agy 时，从快照中丢弃 `agent.name`/`agent.session_id`/`agent.shutdown`/`agent.restore_argv`/`agent.resume_args`/`agent.title`，避免把已结束的会话误恢复；前台进程无法读取时保留变量。恢复命令由白名单重建：保留 argv[0] 与 `--settings`/`--effort`/`--model`/`--permission-mode`/`--dangerously-skip-permissions`/`--add-dir`（含 `=` 写法），最后追加 `--resume <id>`；`-c`、`--continue`、`--resume`、`--session-id`、`--fork-session`、位置 prompt 和未知 flag 一律丢弃，避免重复重启时累积 `--resume` 或重放首条 prompt。命令词是裸 `claude` 且未带权限 flag 时不加引号，交给交互式 zsh 的 `claude` alias 补上 `--dangerously-skip-permissions`（yolo 会话因此保持 yolo）；完整路径或已带权限 flag 的 argv 会加引号，避免 alias 再补一次造成重复。

`agent.*` 是宿主保留命名空间：OSC 1337 `SetUserVar` 对 `agent.` 前缀的名字直接丢弃，防止不可信终端输出注入恢复命令；只有 `set-user-var`（mux PDU）能写。`agent_state` 不受影响。连续恢复多个带 `agent.restore_argv` 的 pane 时自动错峰间隔 1.5 秒（单次恢复总错峰预算上限 30 秒，避免触发 mux 60 秒读超时），普通 shell pane 不延迟；用于错开 `agy` 秒级默认日志名、减少 SQLite 索引锁竞争并打散后台 6 分钟轮询锁相。Claude 恢复时不回写 user vars（其 SessionStart 启动即重新发布）；`agy --conversation` 在首轮对话前不触发 SessionStart/PreInvocation，因此在恢复 `agent.name=agy` 的 pane 时回填 `agent.name`/`agent.session_id`/`agent.shutdown`/`agent.restore_argv`/`agent.title`（不回填瞬态 `agent_state`），使未对话前的标签标题、优雅关闭与再次保存均正常，且退出后仍由前台进程检查自动清除。用 `agent.restore_argv` 启动的 pane，其 `SpawnInfo` 记录保存时的基础 argv，避免重复 save/restore 累积参数。

`agent.resume_args` 已废弃：restore 忽略并记日志（同时存在 `agent.restore_argv` 时降为 debug，只有它单独存在时才 warning，因为那时会话无法恢复）。`--legacy-claude-pending` 一次性适配器已删除；旧 hook 记录的会话由 `session-tabs.sh republish` 在重启前转换成 `agent.restore_argv`（republish 只写这一个变量：旧 hook 已经写过 name/session_id/shutdown，给崩溃后的普通 shell 补 shutdown 会让 close-agent-sessions 空等超时）。

`close-agent-sessions` 批量发送 Esc → Ctrl+C → `/exit\r`。发送每一阶段前重新确认 pane、原会话和 `agent.shutdown`，会话退出后停止发送。Claude Code 以 SessionEnd 清除 user vars 作为退出信号；agy 没有 SessionEnd，改以前台进程名是否仍为 `agy`/`agy.exe`（含自更新改名并解链后的 `agy.<ts>.old (deleted)`、`agy.exe.<ts>.old` 等 `.old` 变体）判断，退出后立即结束等待。`--timeout-seconds` 接受 1 到 3600。`--force` 允许调用方在超时时继续，关闭动作由调用方负责。

`CODEC_VERSION` 为 49。新 CLI 能使用旧协议连接 codec 48 的运行实例来保存、追加恢复及优雅关闭。安全替换要求服务端支持 codec 49。保存结果报告 `panes` 和 `skipped`，恢复结果报告 `failed`、`failed_panes` 和 `replaced`，部分恢复返回非零。`wezterm cli list` 的 `window_index` 按 `WindowId` 排序，`tab_index` 对应标签栏顺序。

没有本地 spawn 命令的 pane（如 SSH 或 tmux domain）在保存时剪枝并计入 `skipped`。若快照会漏掉所有 pane，保存失败并保留原文件。

保存快照及 `.bak` 使用同目录独占临时文件，写完后原子替换，Unix 权限为 `0600`。备份失败时保留原快照；已有 `.bak` 符号链接只替换链接本身，不写入其目标。主快照路径若为符号链接或非普通文件则拒绝保存。临时文件失败时自动清理。

## 三分区标签栏、悬浮详情卡片与 Pin 持久租约（自用）

- **三分区模型（`mux::TabZone`）**：`mux::Tab` 新增 `zone`（`Pinned` / `Normal` / `Shelved`）、`pin_id` 与通用 `meta`（用于跨重启保存 tab 颜色标记等）；Lua `TabInformation` 暴露 `zone`/`is_pinned`/`is_shelved`/`pin_id`/`color_mark`，`MuxTab` 暴露 `get_zone()`/`set_zone()`/`get_pin_id()`/`get_meta()`/`set_meta()`。窗口内始终维持 `[Pinned][Normal][Shelved]` 分区序：新 tab 仅落入 `Normal` 区（`End` 落在 `Shelved` 之前）；拖拽排序与 `MoveTab` 限制在各自区域内，互不越界。
- **紧凑布局与分隔线**：`fancy_tab_bar` 为 `Pinned` 与 `Shelved` 按内容实测紧凑宽度并隐藏关闭按钮 `×`，`Normal` 继续等分剩余像素；`+` 按钮位于 `Normal` 与 `Shelved` 之间，无 `Normal` tab 时通过弹性空白将 `Shelved` 推至右侧状态栏左邻；区界留出较宽缝隙并居中绘制 2px（随 DPI 缩放）、72% 栏高、按 `inactive_tab_edge`→`inactive_tab.fg_color` 提亮的垂直分隔线，同时隐藏各区末尾非活动 tab 的右边框避免双线重影，像素级 hover 命中与活动门框/等待环全区一致。
- **悬浮详情卡片（`tab_tooltip.rs`）**：鼠标悬停任意 tab 约 280 ms 后在 `zindex = 80`（正文与标签装饰之上、模态浮层之下）绘制深色边框卡片，已在其他 tab 打开时横向滑动 0 ms 切换，移出/点击/拖拽/按键/失焦立即关闭。内容通过 Lua 同步事件 `format-tab-tooltip(tab, tabs, panes, config)` 定制，底部标签栏向上弹出、顶部向下弹出并自动水平钳位。另新增 `tab-bar-tab-click` 事件供右键菜单定制。
- **单实例 Pin 持久租约（`mux/src/pins.rs`）**：固定标签持久化在 `<DATA_DIR>/pinned-tabs.json`（可用 `WEZTERM_PINNED_TABS_PATH` 覆盖测试；原子写 + `0600` + `.bak` + 跨平台 `File::lock()` 并发锁），复用 `session.rs` 的 `TabState` 保存完整分屏树、cwd、标题、元数据及 `agent.*`（含实时 `agent.model`/`agent.effort`/`agent.restore_argv`）。新开主窗口（Quake 实例与 `WEZTERM_SKIP_PIN_RESTORE` / 一次性 `<DATA_DIR>/skip-pin-restore` 哨兵跳过）认领全部未消费条目（`lease` 为空或持有 PID 不再是活着的 WezTerm 进程）并以 1.5s 错峰恢复到最左 `Pinned` 区，保持初始普通 tab 聚焦；同进程多开窗口不重复消费。窗口关闭或 `QuitApplication` 先做终态快照并释放租约（保留 Pin）；显式取消 Pin 或确认关闭单个 Pinned tab（专属提示“📌 Really close and unpin this pinned tab?”）才从清单删除。
- **Codex 恢复与实时 Model/Effort 回填**：`session.rs` 同步扩展 `codex` 前台进程存活检查与 `agent.model`/`agent.model_id`/`agent.effort` 恢复回填（覆盖 `agy` 与 `codex`），`restore-workspace` 保留三分区并接管对应 Pin 租约。

## Chrome 风格关闭标签/窗口恢复栈与崩溃自动快照（自用）

- **持久化 LIFO 恢复栈（`mux/src/closed_tabs.rs`）**：主实例保存在 `<DATA_DIR>/closed-tabs.json`，Quake 实例独立保存在 `<DATA_DIR>/closed-tabs-quake.json`（不与主实例交叉，且 Quake 仍跳过 `pinned-tabs.json`；可用 `WEZTERM_CLOSED_TABS_PATH` 覆盖测试；原子写 + `0600` + `.bak` 自动损毁兜底 + `File::lock()`，上限 20 条），复用 `session.rs` 的 `TabState` 完整保存分屏树、cwd、标题、颜色标记 `meta`、分区及 `agent.*`（含 `agent.restore_argv` 与 1.5s 错峰恢复）。
  - 关闭单个 tab（显式关闭 `unpin_and_remove_tab`、关闭最后一个 pane 或 shell `exit`/`Ctrl+D` 自然退出）时在销毁 pane 前捕获 `ClosedEntry::Tab`；关闭仅含 1 个未改动 `$HOME` 默认空壳 tab 的窗口时不压栈，避免覆盖有价值的历史；
  - 关闭窗口（`remove_window_internal` / `QuitApplication`，多窗退出时将当前焦点窗压到栈顶）时打包窗口内全部非 Pinned 标签为 `ClosedEntry::Window`（Pinned 由 `pinned-tabs.json` 独立自动恢复，避免重复）。
- **实时与定时崩溃自动快照（`<DATA_DIR>/live-sessions.json` / `live-sessions-quake.json`）**：在结构变更/cwd/user-var 更新后 2 秒防抖同步，并辅以每 30 秒一次的摘要去重（空闲零磁盘写入）心跳；正常关窗或退出时从活快照中移除并转入恢复栈；若进程崩溃、被强杀或机器重启，下次启动检测到非存活 WezTerm PID 的活快照时自动将其按时间序提升到恢复栈顶（主实例在受控 `wezterm-fork.py -Action Restart` 的一次性 `skip-pin-restore` 哨兵生效时只清理死快照而不重复入栈；Quake 始终提升自己的快照）。`WEZTERM_SKIP_SESSION_HISTORY=1` 可整体跳过。
- **恢复鲁棒性加固（`mux/src/session.rs`、`mux/src/pins.rs`）**：
  - 恢复 `agent.restore_argv` 时自动将存在的 `~/.local/bin`、`~/.cargo/bin`（及 macOS `/opt/homebrew/bin`）拼入子进程 `PATH`，避免桌面/systemd 启动的 GUI 找不到 `agy`/`claude`/`codex`；
  - 若 `agent.restore_argv` 启动失败自动回退到基础 shell（保留分屏/目录/标题/颜色，不丢失标签）；
  - 若保存的本地 cwd（如已删 worktree/临时目录）不存在，自动向上回退到最近的现存祖先目录或 `$HOME`；
  - 前台正运行 `agy`/`codex`/`claude` 但尚未通过 hook 发布 `agent.restore_argv`（例如刚启动尚未发消息）时，直接从 `LocalProcessInfo::argv` 按白名单合成恢复参数；
  - `pinned-tabs.json`、`closed-tabs.json`、`live-sessions.json` 在主文件截断/损坏时自动从 `.bak` 恢复；`is_quake_mode()` 同时识别 `config.quake.enabled` 与 `--class *quake*`。
- **Lua 恢复与历史选择器接口（`MuxWindow:reopen_closed()` / `reopen_closed_by_id(id)` / `closed_history_list()` / `closed_history_count()`）**：不改 codec 协议（不升 `CODEC_VERSION`）。弹出栈顶或指定 ID 记录：
  - `Tab`：恢复到当前窗口对应分区内的原索引并激活（若为单 tab 窗口关闭且当前窗口仅剩 1 个空闲普通空 tab，则原地替换该空 tab）；若原为 `Pinned`，重新分配 `pin_id` 并同步 `pinned-tabs.json`；
  - `Window`：若当前窗口仅剩 1 个空闲普通空 tab（不计 Pinned，单 pane、无手动标题、无活跃 agent、前台为空闲 shell），直接恢复到当前窗口并替换该空 tab（保留已有 Pinned）；否则（当前窗口已有多个非 Pinned 标签或有运行中程序且待恢复 ≥ 2 个 tab）新开独立窗口恢复并聚焦；若全部恢复失败则将记录压回栈顶避免丢失。

## Chrome 风格可折叠 Tab 组（自用）

- **数据模型与不变量（`mux/src/tab.rs`、`mux/src/window.rs`、`mux/src/lib.rs`）**：新增 `TabGroup { id, title, color, collapsed }`，仅存在于 `Normal` 区（`[Pinned][Normal(含分组)][Shelved]`）。将标签 Pin 或 Shelve 时自动移出组；组内所有标签始终保持连续槽位，最后一个标签离开或关闭时自动清理空组，允许单标签组。活动标签永不隐藏在折叠组内：折叠含活动标签的组时切向相邻可见标签（全窗无其他可见标签则拒绝折叠返回 `false`）；显式激活折叠组内标签（`Alt+1..9`、`Ctrl+Shift+J`、`Tab:activate()`、Tab Navigator、通知点击）自动展开该组；`Ctrl+Tab` 与鼠标滚轮切换跳过折叠组，关闭当前标签回退最近活跃标签时优先回退可见标签。不改动 codec 协议（`CODEC_VERSION` 保持 49），Quake 与主窗口均可使用。
- **视觉呈现与布局（`wezterm-gui/src/tabbar.rs`、`fancy_tab_bar.rs`、`tab_tooltip.rs`）**：
  - 每个分组在左侧渲染紧凑彩色圆角胶囊头（自动按 WCAG 亮度选深/浅文字色）：展开态显示组名（匿名组显示 `●`）；折叠态隐藏组内标签释放均宽份额，胶囊显示 `组名 (N)` / `● (N)` 并聚合组内最高优先级 Agent 徽章（`🔔 > ⏳ > ⚠ > ✅`），有等待态 pane 时胶囊点亮 `waiting_tab_edge` 等待环；
  - 展开态在远离终端内容一侧（底部标签栏即最底边，顶部标签栏即最顶边）于 zindex 20 绘制连续组色粗条贯穿胶囊至组末标签；内容侧保持现有 Chrome 活动门框与全窗分隔线（组内标签的底色与 `U+001D` 强调色均取组色，退组后自动还原单标签色环）；
  - 悬停组头胶囊约 280 ms 弹出 zindex 80 悬浮卡片（Lua `format-group-tooltip` 事件，含 Rust 兜底），列出组名、折叠态与组内全部成员标签及各自 Agent 状态。
- **交互、拖拽与键位（`mouseevent.rs`、`termwindow/mod.rs`、`confirm_close_pane.rs`）**：
  - 组头胶囊左键单击折叠/展开（拒绝时触发 `tab-bar-group-collapse-refused`）、右键触发 `tab-bar-group-click` 弹出管理菜单、中键忽略；
  - 拖拽普通标签支持组内重排、左跨胶囊或右跨迟滞阈值进/出展开组、以及整块跳过已折叠胶囊不自动吸入；拖拽组头胶囊可将整组（胶囊 + 全部成员，无论展开或折叠）在 `Normal` 区整体平移重排并抬升至拖拽装饰层，`Esc` 取消并还原原槽位与原分组（含已解散的 1-tab 组）；`Ctrl+Shift+PageUp/PageDown`（`move_tab_relative_chrome`）与拖拽语义一致；
  - `MuxWindow` 与 `MuxTab` 暴露完整 Lua API（`tab_groups`/`get_tab_group`/`create_tab_group`/`update_tab_group`/`set_tab_group_collapsed`/`ungroup_tabs`/`close_tab_group`/`move_group_to_new_window`，`tab:get_group`/`set_group`），`GuiWin:close_tab_group` 弹出原生确认浮层；`move_group_to_new_window` 支持无重启热迁移活进程到新窗（全窗仅该组时拒绝）。
- **会话持久化与恢复栈（`session.rs`、`closed_tabs.rs`）**：`save-workspace`/`restore-workspace`（`WindowState.groups` + `TabState.group_id`，向后兼容旧快照）与 `live-sessions.json` 崩溃快照完整保留分组；关闭整组作为单条 `ClosedEntry::Group` 压入 `closed-tabs` LIFO 恢复栈一键还原；单关组内标签在 `ClosedEntry::Tab` 中记录原组快照，恢复时自动插回原组（组已消失则按原名/原色重建）。

## 日常维护入口

日常维护入口是 dotfiles 仓库（`sean2077/dotfiles`）的 `scripts/wezterm-fork.py`。脚本同步分支和依赖，验证构建后推送并安装整组运行时文件，再修复启动入口。`patched` 上的 Fork checks 运行 Windows 和 Linux 构建与单测，Linux 还会用独立 mux server 运行 CLI 恢复回归。

## 回拉上游

一律用 merge，不 rebase：补丁提交保持原哈希，`patched` 历史只增不改，推送不需要 force。2026-11-08 之前 `patched` 是按 rebase 维护的，那段历史保持原样。

```sh
git fetch upstream
git switch main && git merge --ff-only upstream/main && git push origin main
git switch patched && git merge --no-ff main
# 上游会 bump deps/ 下的 gitlink；merge 只改 index，必须同步 submodule 工作树
git submodule sync --recursive && git submodule update --init --recursive
# 冲突时逐个解决后 git commit；补丁已被上游合并的话，确认后用 git revert 去掉它，并更新上面的补丁清单
# 同时检查 codec/src/lib.rs 的 PDU 编号没有重复（pdu_discriminants_are_unique 单测会拦住）
git push origin patched
```

查看当前补丁（跳过 merge 提交和内容已与上游等价的提交）：`git log --oneline --no-merges --cherry-pick --right-only main...patched`。

## 构建与安装（Windows）

前提：VS 2022 Build Tools（MSVC）、Rust stable MSVC 工具链、原生 Windows Perl（上游 CI 同款 Strawberry Perl；MSYS 的 perl 无法构建 vendored OpenSSL）。本机用的是便携版 `~/.local/opt/strawberry-perl`。

Fork checks 额外通过 `OPENSSL_SRC_PERL` 指定 Strawberry Perl 的完整路径，并在编译前检查 `MSWin32` 和 `IPC::Cmd`。只写 `GITHUB_PATH` 不够：Git Bash 启动时仍可能将自己的 Perl 放到前面。

```powershell
$env:PATH = "$env:USERPROFILE\.local\opt\strawberry-perl\perl\bin;" + $env:PATH
cargo build --release -p wezterm -p wezterm-gui -p wezterm-mux-server -p strip-ansi-escapes
```

安装目录是 `~/.local/opt/wezterm`。构建会把运行时文件（`conpty.dll`、`OpenConsole.exe`、`libEGL.dll`、`libGLESv2.dll`、`mesa/opengl32.dll`）一起放进 `target/release`，与 4 个 exe 一并复制过去即可。运行中的 WezTerm 会占用 exe，但 Windows 允许重命名被占用的文件：先把旧文件改名，再复制新文件（脚本就是这么做的）。

复用已有进程要求启动器和正在运行的 GUI 是**同一个 exe 路径**，所以任务栏、开始菜单、右键菜单要全部指向同一个安装目录。

验证方法：用 `--class` 指定一个测试类名，从两个不同的工作目录各执行一次 `wezterm-gui.exe start --class <测试类名>`，应该始终只有一个进程；在 WezTerm 外执行 `wezterm cli --class <测试类名> list`，应该能列出窗口。
