# Concord Android CLI（非官方 ARM64 独立构建）

普通版使用上游 Concord 内核，未加入 FlClash-Smart 扩展。适用于 Android 7.0+（API 24）ARM64，不是 APK 或 libconcord.so，不需要 FlClash。版本输出含构建类型和源码提交前 12 位，完整提交见 SOURCE_COMMIT。

在电脑上核对 SHA256SUMS，将文件放进安卓 shell 有权执行且仅自己使用的新目录。不要从共享存储直接执行。以下是设备端的示例，在该目录中运行：

```sh
chmod 700 concord
export TMPDIR="$PWD"
./concord --version
./concord -t -c "$PWD/example.yaml"
# 在 Android 目标平台解析该配置：
./concord -t --android -c "$PWD/example.yaml"
./concord run -d "$PWD/home" -c "$PWD/example.yaml"
```

示例仅提供 127.0.0.1:29871 上的 HTTP / SOCKS5 直连代理，无远程节点，无认证，不接管系统流量。仅用于可信测试设备。请避免占用已有端口。前台 Ctrl+C 停止。工作目录须独立，内核会维护其中的配置副本。

## Android 管理器兼容模式

支持 `-t -d <绝对目录> -f <绝对配置路径>` 预检，启动时去掉 `-t`。版本参数为 `--version`、`-v` 或 `version`。

在支持自定义更新源的 BoxProxy 中，只使用闲置的 `meow` 槽位；这是 Concord，不是 Meow。若已装 Meow，先导出其二进制和配置。关闭同槽其他更新源；两个版本只能二选一，不能同时生效。不要覆盖 `mihomo`。

选 GitHub Release、最新稳定版、启用正则、包内路径 `concord`。首次关闭自动检查，确认能启动后再打开。按发布页核对压缩包 SHA-256；固定旧包的散列不能用于后续版本。

本版发布文件匹配规则：`^concord-android-arm64[.]zip$`。

选 Redirect，关闭 TUN。此模式由外部管理器负责系统转发，独立程序没有 VPN 文件描述符，拒绝启用 TUN 的配置。Redirect 不能代表 UDP 已接管；不宣称 TUN、混合模式或全设备流量可用。

程序只在给定目录的 `concord-state` 子目录中维护工作副本和缓存。请调整依赖本地文件的相对路径；切换版本前停止服务，必要时备份此子目录。支持 SIGHUP 重读源配置、SIGTERM 停止。失败时停止试用并切回原核心和配置。

Android 会过滤低于 1024 的监听端口，管理模式遇到此类配置、空文件或无效配置时会报错。请使用高端口，例如 DNS 1053。不附带 Tailscale 配套库。
