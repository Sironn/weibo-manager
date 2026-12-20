// 文件命名模板模块：集中声明占位符、默认模板与文件系统安全处理，供设置预览和后续下载逻辑共用。
export interface TemplateValues {
  USER_SCREEN_NAME: string;
  USER_ID: string;
  POST_DATETIME: string;
  POST_DATE: string;
  POST_ID: string;
  POST_BID: string;
  MEDIA_INDEX: string;
  MEDIA_ID: string;
}

// 模板配置分别管理下载文件名与用户文件夹名。
export interface FilenameSettings {
  fileTemplate: string;
  folderTemplate: string;
}

// 变量说明与占位符集中维护，设置界面通过此表生成可选变量。
export interface TemplateVariable {
  token: `%${string}%`;
  label: string;
  description: string;
}

export const filenameVariables: TemplateVariable[] = [
  { token: "%USER_SCREEN_NAME%", label: "用户名", description: "微博用户昵称或屏幕名称" },
  { token: "%USER_ID%", label: "用户 UID", description: "微博用户的数字 UID" },
  { token: "%POST_DATETIME%", label: "发文日期时间", description: "微博发布时间，格式为 YYYY-MM-DD HH:MM:SS" },
  { token: "%POST_DATE%", label: "发文日期", description: "微博发布时间的日期部分，格式为 YYYY-MM-DD" },
  { token: "%POST_ID%", label: "博文 ID", description: "当前微博的唯一数字标识" },
  { token: "%POST_BID%", label: "博文短 ID", description: "当前微博的短链接 ID，例如 RsVVKcIKO" },
  { token: "%MEDIA_INDEX%", label: "资源索引", description: "同一条微博内媒体单元的序号，从 1 开始" },
  { token: "%MEDIA_ID%", label: "媒体 ID", description: "图片 pid、视频对象 ID 或实况静态图 pid" },
];

// 默认模板直接体现用户可自由编辑的占位符格式；扩展名由下载逻辑自动补，不再写进模板。
export const defaultFilenameSettings: FilenameSettings = {
  fileTemplate: "%USER_SCREEN_NAME% [%POST_DATETIME%] %POST_ID%_%MEDIA_INDEX%",
  folderTemplate: "%USER_SCREEN_NAME%",
};

// 将动态字段和用户输入规范化，避免路径分隔符及 Windows 非法文件名字符进入名称。
export function sanitizeFilenamePart(value: string): string {
  return value
    .replace(/[<>"/\\|?*\u0000-\u001F]/g, "-").replace(/:/g, "ː")
    .replace(/\s+/g, " ")
    .replace(/[. ]+$/g, "")
    .trim()
    .slice(0, 180);
}

// 解析模板中的已知占位符；未识别或为空的变量将被移除，不留下 %TOKEN% 原文。
export function renderFilenameTemplate(template: string, values: TemplateValues, fallback: string): string {
  const rendered = template.replace(/%([A-Z_]+)%/g, (placeholder) => {
    const value = values[placeholder.slice(1, -1) as keyof TemplateValues];
    return value == null ? "" : value;
  });
  return sanitizeFilenamePart(rendered) || fallback;
}

// 生成单个媒体文件名：扩展名不再写进模板，统一按媒体实际类型自动追加。
export function buildFilename(template: string, values: TemplateValues, ext: string): string {
  const filename = renderFilenameTemplate(template, values, "weibo-media");
  const suffix = ext.trim().replace(/^\.+/, "").toLowerCase();
  if (!suffix) return filename;
  const maxBase = 180 - suffix.length - 1;
  const base = filename.length > maxBase ? filename.slice(0, maxBase).replace(/[. ]+$/g, "") : filename;
  return `${base}.${suffix}`;
}

// 生成用户下载文件夹名；不附加扩展名，也不按媒体类型拆分子目录。
export function buildFolderName(template: string, values: TemplateValues): string {
  return renderFilenameTemplate(template, values, "weibo-downloads");
}
