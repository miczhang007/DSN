// 产品静态信息（品牌、仓库、隐私政策、本版更新概要）。
// 版本号 versionLabel 仍由 App.vue 维护：AGENTS.md 要求每次改应用代码都同步它。

export const productName = "桌面便签";
export const productFullName = "桌面便签 / StickyNote";
export const repositoryUrl = "https://github.com/miczhang007/DSN";
export const privacyPolicyUrl = "https://github.com/miczhang007/DSN/blob/main/PRIVACY.md";

// 本版更新概要：只列用户能感知的关键变化，保持简略，随版本发布更新。
export const releaseNotes = [
  "任务新增「描述」：与标题一起填写、展示与编辑",
  "新建任务不再带入上一次填写的内容",
  "新增「钉在桌面」：便签置底显示，不遮挡其它应用，顶部图钉表示已钉住",
  "钉住时锁定位置、禁用最小化，取消后恢复圆角、阴影与任务栏入口",
  "修复钉住后按 Win+D 卡死、退出异常的问题",
];
