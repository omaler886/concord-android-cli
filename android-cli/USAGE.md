# Concord Android CLI（非官方 ARM64 独立构建）

普通版使用上游 Concord 内核，未加入 FlClash-Smart 扩展。适用于 Android 7.0+（API 24）ARM64，不是 APK 或 libconcord.so，不需要 FlClash。版本号沿用上游，具体源码提交见 SOURCE_COMMIT。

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

本构建不提供 Android VPNService、自动路由、Tailscale 配套库或 boxproxy 的替换脚本。不要把它改名覆盖 mihomo；参数、生命周期及平台权限不同。`-t` 是配置检查，不能证明运行成功。
