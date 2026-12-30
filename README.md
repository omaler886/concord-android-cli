# Concord Android ARM64 · 受管与独立四版

本仓库为独立 Android CLI 构建，不是官方 APK。默认分支只存放自动化；源码见 [普通版](https://github.com/omaler886/concord-android-cli/tree/android-cli)、[Smart](https://github.com/omaler886/concord-android-cli/tree/smart) 和 [上游镜像](https://github.com/omaler886/concord-android-cli/tree/main)。

## 下载和使用

- [稳定渠道](https://github.com/omaler886/concord-android-cli/releases/tag/android-latest)：普通 `concord-android-arm64.zip` 和 Smart `concord-smart-android-arm64.zip` 二选一。Smart 镜像与 [Smart 原包](https://github.com/omaler886/concord-android-cli/releases/tag/smart-latest) 一致，使用对应的 `.sha256`。
- 解压后校验 SHA256SUMS，阅读 USAGE.md；包内程序为 `concord`。BoxProxy 使用闲置的 meow 槽及精确文件名，先验证 Redirect。不要覆盖其他内核或同时启动两个版本。
- 上述两个受管版本的 Root TUN 需权限和外部路由管理，设置 `auto-route: false`，不要启用自动重定向或严格路由。程序不接管系统路由、防火墙或 DNS。手机安装和重启不属于本工作流。

### 独立 Root 裸版

[android-bare](https://github.com/omaler886/concord-android-cli/tree/android-bare) 继承 android-cli，[smart-bare](https://github.com/omaler886/concord-android-cli/tree/smart-bare) 继承 smart。两版只在独立路由、启动和打包范围内与受管版不同，Smart 的 Rust 源码必须完全一致。

下方工作流的 Artifacts 是待验收候选（申请保留 90 天），不是新的完整验收发布。校验 SHA256SUMS 和 SOURCE_COMMIT，按 USAGE.md 恢复可执行权限。裸版不进入受管 Release。独立模式需 Root 和路由权限，不能和接管路由的其他工具同时启用；只在具备 USB 恢复条件的隔离设备上测试。

## 构建与恢复

[四版工作流](https://github.com/omaler886/concord-android-cli/actions/workflows/paired.yml) 于 UTC 00:23、06:23、12:23、18:23 定时检查，在 automation 上手动触发可重建四版（包括单独更改裸版后），受管渠道完整时不重复发布。GitHub 可能延迟调度。无源码变化且已有完整双渠道和可回退备份时跳过编译。
Concord 的 main 快进到官方 main，保留两个产品分支的修改。Smart 按来源记录提取 FlClash-Smart 主分支的算法模块和已移植集成补丁差异。GoKernelSmart 分类表保持固定；不执行外部生成器。受保护文件变动、来源历史重写、集成基线变化、未识别布局或冲突需人工审查。
当前生产分支提升与 Release 暂停，定时任务仅规划和构建候选。Android Mixed 非 DNS 双版、TProxy 退出、Redirect 计数、DNS 原型及真机出口、DNS、ICE、恢复矩阵验收完成前，不解除 publish hold。宿主构建成功不能解除该限制。
本次保护路径审查仅批准 `7305c410cbba7d09e75aef7f9e74c8cf85f375c3` 到 `6c554b4ef528eab5ab246ccfeb2dd3ad6b50b517` 的精确五文件差异，路径、状态、新旧 mode 和完整 blob 均由原生 Rust reviewer 固定。其他版本或任一额外差异仍停止；原保护范围不缩小。
Rust 控制器把受管候选分别合入对应裸版，不允许独立算法分叉或两版路由实现漂移；冲突停止，不强推。构建任务只读。四版都要通过受管启动、配置、回环、TUN 及对应专项检测和 Android ARM64 ELF 校验，才允许提升提交和发布。不要把宿主回环测试视作 Android 整机接管测试。
发布前备份上一个一致版本，Smart 先切换，再切换普通与镜像。GitHub 资产替换不是原子事务，出错时尽力恢复，强制中断后需核对两渠道。归档异常可重新运行。失败详情见 Actions 与 Issues。
从 [历史发布](https://github.com/omaler886/concord-android-cli/releases) 选择 `android-history-` 开头的版本（最近五组，含当前），验证 SHA256SUMS 后，在停服务并保留原配置及状态目录的前提下切回旧程序。回退源码使用新的修复或 revert 提交，勿重写产品分支。
维护者可在 Actions 停用调度；要恢复原布局，先停工作流，再把默认分支设回 main。独立版约束测试：`rustc --edition 2024 --test controller/variants.rs -o variants-test && ./variants-test`。原有受管控制器离线测试：`python3 -B -m unittest discover -s controller -v`。
