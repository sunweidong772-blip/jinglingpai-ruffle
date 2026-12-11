# 热血精灵派（Ruffle 专用壳 · 个人自用实验项目）

一个个人自用的实验性 Android 壳：基于开源 Flash 模拟器 **Ruffle** 的官方 Android 应用（[ruffle-rs/ruffle-android](https://github.com/ruffle-rs/ruffle-android)）做最小修改，启动后自动加载一个仍在运营的网页游戏的公开入口 SWF，在手机上以横屏方式运行原版 Flash 客户端。

## 与上游的差异（仅此几处）

- 修复导航器 base URL：用真实 SWF 地址作为相对资源解析基准（上游写死 `file://movie.swf`，多文件游戏会白屏）；
- 入口写死为该游戏的公开客户端地址，打开即加载，无需手动输入 URL；
- 播放器 Activity 固定横屏（sensorLandscape）；
- 包名 `com.xiaofangkuai.jinglingpai`、应用名「热血精灵派」、图标取自该游戏客户端的公开素材。

本仓库**不包含任何游戏资源文件**：全部游戏内容在运行时由客户端从游戏官方服务器按需拉取，与在电脑浏览器中打开该游戏无异。

## 许可与声明

- 本项目代码源自 Ruffle / ruffle-android，遵循其 **MIT / Apache-2.0** 双许可（见 `LICENSE.md`）；`vendor/` 下第三方组件保留各自许可文件。
- 本项目与游戏运营方无任何关联；仅供个人学习与自用，不提供下载分发服务，不用于任何商业用途。
- 构建：GitHub Actions 工作流 `Build Jinglingpai`（workflow_dispatch 手动触发），产物为 arm64-v8a 的 release APK（无仓库签名 secret 时 CI 自动生成 dummy keystore 签名）。
