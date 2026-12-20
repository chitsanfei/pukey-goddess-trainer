<div align="center">
    <hr>
    <img src="./docs/icon.png" height="200" alt="PUKEY GODDESS SHOT TRICK Trainer">
    <h1>PUKEY GODDESS SHOT TRICK Trainer</h1>
    <b>一个用 Rust 编写的《酒鬼女神的酒诡》单机修改器：DLL 注入、一键获胜、锁定醉酒值</b>
</div>

---

## 这是什么

`PUKEY GODDESS SHOT TRICK Trainer` 是面向 Steam 单机游戏《酒鬼女神的酒诡》（PUKEY GODDESS SHOT TRICK）的进程内内存修改器，全部代码用 Rust 编写，不依赖任何第三方 crate。

- **`injector.exe`**：Win32 图形界面（Inject / Dump / Win / Info / Clear / Freeze Alcohol / Unfreeze / Exit + 状态栏），负责查找游戏进程、以绝对路径 `LoadLibraryW` + `CreateRemoteThread` 注入 `payload.dll`，并通过命名管道 `\\.\pipe\pukey_trainer_<pid>` 发送命令。
- **`payload.dll`**：注入到游戏进程里的 `cdylib`，在独立线程中完成 UE 反射扫描、内存读写、一键获胜、醉酒值锁定和全局热键；`DllMain` 只创建工作线程，不阻塞游戏启动与退出。
- **`protocol`**：注入器与 DLL 共享的管道名、命令字和响应结束标记，以及写入值常量（对手 999 / 自己 0）。

**实测环境**

| 项目 | 值 |
| --- | --- |
| 游戏 | PUKEY GODDESS SHOT TRICK（酒鬼女神的酒诡）Steam 单机版 |
| 版本 | v1.0.1.3088，UE 5.8（`++UE5+Release-5.8-CL-58902052`，Bacchus / ChobiScript 分支） |
| 进程名 | `PUKEY_GODDESS_SHOT_TRICK-Win64-Shipping.exe` |
| 注入方式 | `OpenProcess` + `VirtualAllocEx`/`WriteProcessMemory` + `CreateRemoteThread(LoadLibraryW)`，DLL 始终留在修改器自己的目录 |
| 退出方式 | 先向 DLL 发送 `quit` 停止线程，再远程 `FreeLibrary` 卸载，游戏继续运行 |

**定位原理**：不依赖固定模块基址或硬编码地址。每次注入后扫描 `FNamePool` 结构特征、以 `Class` UObject 为锚点枚举 `GUObjectArray`，动态定位 `BCS_DrinkerStatusComponent` 的实例（路径中 `BP_BT0000_C` 为对手 FEMME，`BP_PL0000_C` 为玩家）和 UFunction。本版本实测偏移：`bBusted` +0x120、`AlcoholCurrent` +0x124（int32 原始量纲）、`AlcoholPrevious` +0x128、`AlcoholMax` +0x12C、`AlcoholCurrentPercent` +0x130；`ProcessEvent` 虚表槽 0x4A。一键获胜会同时把对手 `AlcoholCurrent` 写成 999（若其上限已 ≥999 则写上限 +2）、自己写成 0，并调用 `Bust()`，由游戏自身的结算剧情判定胜利。锁醉酒值由专用线程每 8 ms 把玩家值写回 0，写前用 `VirtualQuery` 确认目标页可写。

修改器**不会往游戏安装目录写任何文件**，不联网、不写注册表、不修改游戏文件。

## 怎么用

1. 构建或下载 `injector.exe` 和 `payload.dll`，放在**同一个修改器目录**（例如桌面上的 `pukey-trainer/`），不要放进游戏安装目录。
2. 启动游戏并进入一局对局（能看到 FEMME / YOU 醉酒值面板的牌桌界面）。
3. 双击 `injector.exe`（不带参数即打开窗口）：
   - **1. Inject**：查找游戏进程并注入 `payload.dll`（已注入时会直接报告）。
   - **3. Win**：一键获胜——对手写成 999、自己写成 0，并触发对手 `Bust()` 结算。
   - **Freeze Alcohol / Unfreeze**：把玩家醉酒值锁在 0 / 解除所有锁定。
   - **2. Dump / Info / Clear**：导出诊断信息到修改器目录、查看管道信息、清空日志框。
   - **4. Exit**（或窗口右上角 ×）：让 DLL 停止线程并卸载，再关闭修改器，游戏继续运行。
   - **状态栏**实时显示游戏运行状态、已附加 PID、是否已注入、最近一次写入值（如 `写入：FEMME=999 / YOU=0`）。
4. 游戏内全局热键（注入后生效，成功/失败带不同提示音）：

| 热键 | 功能 |
| --- | --- |
| **F8** | 一键获胜（对手 999 / 自己 0） |
| **F9** | 锁定自己的醉酒值为 0 |
| **F10** | 解除锁定 |

5. 命令行等价用法（在修改器目录中执行）：

```text
injector.exe inject
injector.exe ping
injector.exe win
injector.exe freezep 0
injector.exe unfreeze 0
injector.exe locks
injector.exe eject
injector.exe gui
```

**游戏更新后怎么重新定位**：若 `win` 返回 `ERR: ... not found`，先注入，再用诊断命令查看新的类、实例与字段偏移：

```text
injector.exe classes drinker
injector.exe inst BCS_DrinkerStatusComponent
injector.exe funcs BCS_DrinkerStatusComponent
injector.exe props BCS_DrinkerStatusComponent
```

把 `props` 输出的新偏移同步到 `payload/src/ipc.rs` 中的 `0x120/0x124/0x12C`；若函数改名或 `Bust` 被移除，可改用 `SetCurrentAlcohol` / `AddCurrentAlcohol` 或仅写超上限值让游戏自行结算；若 `ProcessEvent` 虚表槽变化，修改 `payload/src/ipc.rs` 中的 `0x4A` 后重新构建。扫描按结构特征进行，重启游戏后地址会自动重新计算。

## 警告

- **仅限单机**：本修改器只用于单人离线模式，请勿在联机、排行榜、多人或任何联网场景使用。
- 修改游戏内存**可能触发反作弊机制或导致账号被封禁**，由此产生的一切后果由使用者自行承担。
- **游戏更新后很可能失效**（偏移、函数或虚表槽发生变化），需要按上文方法重新定位并构建。
- 修改器本身不写注册表、不改游戏文件、不联网，但内存修改可能导致游戏崩溃、剧情异常或存档问题，请自行评估风险。
- 仅供学习与交流使用，请支持正版游戏。

## 构建

需要 Windows x64 与 Rust stable 工具链（`cargo`、`rustfmt`、`clippy`），无外部依赖：

```text
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release --workspace
```

构建产物位于 `target/release/injector.exe` 与 `target/release/payload.dll`，将两者放在同一目录即可直接运行（GUI 动画帧已内嵌进 `injector.exe`，无外部资源依赖）。仓库的 GitHub Actions（`windows-latest`）会自动执行格式检查、Clippy、发布构建，并把 `injector.exe` 与 `payload.dll` 作为 artifact 上传，下载解压后即可使用。

## 许可证

本仓库中由 chitsanfei 原创的代码以源码可用（source-available）方式发布，适用 [MIT + NO CLAUDE License (MITNC-1.0)](./LICENSE)。

本许可证不涵盖第三方材料，包括 `docs/icon.png` 及第三方游戏素材。此变更不影响先前发布版本所适用的原许可条款。
