import { defineStore } from "pinia";

export const useSettingStore = defineStore("Setting", {
  state: () => ({
    downloadPath: "",
    downloadCount: 4, // 下载数
    threadCount: 16, // 线程数
    autoRetryDownload: false, // 一轮下载后仍有分片缺失时，是否自动重试整轮下载直到完成
    speedLimitKb: 0, // 全局单任务下载限速 (KB/s)，0 表示不限速
    speedLimitMode: "preset", // 限速模式: preset | custom
    speedLimitUnit: "MB/s", // 限速显示单位: KB/s | MB/s
    mergeCount: 2, // 最大同时合并任务数
    outputFormat: "mp4", // 默认输出封装格式: mp4 | mkv | ts
    proxyUrl: "", // 可选：HTTP/SOCKS5 代理地址（例如 http://127.0.0.1:7890）
    physicalCores: 1, // 物理核心数
    logicalCores: 4, // 逻辑核心数
    isDeleteDownloadFile: false, // 是否删除下载原文件
    deepLinkAutoDownload: false, // 深链（m3u8dl://）是否直接开始下载，false 时弹出新建下载界面确认
    enableNotification: true, // 下载完成是否弹出系统通知
    minimizeOnClose: true, // false 退出程序  true 最小化
    logLevel: "Info", // 日志级别
    lastRoute: "dList", // 上次关闭时的路由，用于重建窗口时恢复
  }),
  actions: {},
  persist: true, // 启用持久化
});
