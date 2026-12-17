# Changelog

User-facing notes, newest first, one `## <version>` section per release (version without the `v`). The release
workflow puts the section for the tag at the top of the GitHub release notes, and Plaid shows it in 设置 › 关于 before
and after an in-app update. Write it in Chinese for users; a release without a section ships with no notes in the app.

## 0.11.64

- macOS 应用内更新：新版本下载好后，离开电脑 5 分钟时自动安装并重启，退出 Plaid 时也会安装；可在 关于 › 自动安装更新 关闭
- 点「重启以更新」后，新版本会重新打开设置窗口，停在原来的页面；听写进行中会等结束后再更新
- 更新完成后窗口顶部提示新版本号，可查看本次更新内容
- 使用 Plaid Cloud 时，不再每次启动都弹出引导窗口
- 设置 › 通用 › 启动 可隐藏菜单栏图标；隐藏后从启动台、Spotlight 或访达再次打开 Plaid 回到设置
- 开关、选项卡、侧栏、展开箭头、菜单和引导页加了过渡动效；系统开启「减少动态效果」时不播放
- 历史里重新润色时的加载图标会转动了
