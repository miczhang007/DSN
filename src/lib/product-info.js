// 产品静态信息（品牌、仓库、隐私政策、本版更新概要）。
// 版本号 versionLabel 仍由 App.vue 维护：AGENTS.md 要求每次改应用代码都同步它。

export const productName = "桌面便签";
export const productFullName = "桌面便签 / StickyNote";
export const repositoryUrl = "https://github.com/miczhang007/DSN";
export const privacyPolicyUrl = "https://github.com/miczhang007/DSN/blob/main/PRIVACY.md";

// 本版更新概要：只写新增与更新的功能，不写开发过程与内部修复，保持简略。
export const releaseNotes = [
  "任务新增「描述」字段：与标题一起填写、展示与编辑",
  "新增「钉在桌面」：便签置底显示，不遮挡其它应用，顶部显示图钉标记",
  "钉在桌面时锁定便签位置，并收起最小化入口，避免便签被藏起来找不回",
  "取消钉在桌面后恢复便签原有的圆角、阴影与任务栏入口",
];
