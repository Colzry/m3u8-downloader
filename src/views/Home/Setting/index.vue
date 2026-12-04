<script setup>
import PageHeader from "@/views/Home/components/PageHeader.vue";
import MainWrapper from "@/views/Home/components/MainWrapper.vue";
import { useSettingStore } from "@/store/SettingStore.js";
import { open } from "@tauri-apps/plugin-dialog";
import { openPath, openUrl } from "@tauri-apps/plugin-opener";
import { appLogDir } from "@tauri-apps/api/path";
import {
    HelpCircleOutline,
    CloudDownloadOutline,
    CheckmarkCircleOutline,
    CloseCircleOutline,
    DownloadOutline,
    RefreshOutline,
} from "@vicons/ionicons5";
import { ref, shallowRef, computed } from "vue";
import { marked } from "marked";
import { X, FolderOpen } from "@lucide/vue";

// 引入官方的 updater 和 process 插件 API
import { check } from "@tauri-apps/plugin-updater";
import { relaunch } from "@tauri-apps/plugin-process";
import { createMockUpdate } from "@/utils/mockUpdate.js";

const version = import.meta.env.VITE_APP_VERSION;
const settingStore = useSettingStore();
const isWindows =
    /windows/i.test(navigator.userAgent) ||
    /win/i.test(navigator.platform || "");

const selectFolder = async () => {
    const selectDirectory = await open({
        directory: true,
        multiple: false,
        title: "选择下载目录",
    });
    if (selectDirectory) {
        settingStore.downloadPath = selectDirectory;
    }
};

const LOG_LEVEL_OPTIONS = [
    { label: "Trace", value: "Trace" },
    { label: "Debug", value: "Debug" },
    { label: "Info", value: "Info" },
    { label: "Warn", value: "Warn" },
    { label: "Error", value: "Error" },
    { label: "Off", value: "Off" },
];

const OUTPUT_FORMAT_OPTIONS = [
    { label: "MP4（通用推荐）", value: "mp4" },
    { label: "MKV（多轨/字幕兼容性最佳）", value: "mkv" },
    { label: "TS（原始流封装）", value: "ts" },
];

const SPEED_LIMIT_PRESETS = [
    { label: "不限速", value: 0 },
    { label: "512 KB/s", value: 512 },
    { label: "1 MB/s", value: 1024 },
    { label: "2 MB/s", value: 2048 },
    { label: "5 MB/s", value: 5120 },
    { label: "10 MB/s", value: 10240 },
    { label: "20 MB/s", value: 20480 },
    { label: "自定义", value: "custom" },
];

const SPEED_UNIT_OPTIONS = [
    { label: "KB/s", value: "KB/s" },
    { label: "MB/s", value: "MB/s" },
];

const PRESET_VALUES = new Set([0, 512, 1024, 2048, 5120, 10240, 20480]);

const speedPresetValue = computed(() => {
    if (
        settingStore.speedLimitMode === "custom" ||
        !PRESET_VALUES.has(settingStore.speedLimitKb)
    ) {
        return "custom";
    }
    return settingStore.speedLimitKb;
});

const customSpeedInput = computed({
    get() {
        const kb = Number(settingStore.speedLimitKb) || 0;
        if (settingStore.speedLimitUnit === "MB/s") {
            return Number((kb / 1024).toFixed(2));
        }
        return kb;
    },
    set(val) {
        const num = Number(val);
        if (!Number.isFinite(num) || num < 0) {
            settingStore.speedLimitKb = 0;
            return;
        }
        const factor = settingStore.speedLimitUnit === "MB/s" ? 1024 : 1;
        settingStore.speedLimitKb = Math.round(num * factor);
    },
});

const onSpeedPresetChange = (val) => {
    if (val === "custom") {
        settingStore.speedLimitMode = "custom";
        if (!settingStore.speedLimitKb || settingStore.speedLimitKb <= 0) {
            settingStore.speedLimitUnit = settingStore.speedLimitUnit || "MB/s";
            settingStore.speedLimitKb =
                settingStore.speedLimitUnit === "MB/s" ? 1024 : 512;
        }
        return;
    }
    settingStore.speedLimitMode = "preset";
    settingStore.speedLimitKb = Number(val) || 0;
    if (val > 0) {
        settingStore.speedLimitUnit =
            val >= 1024 && val % 1024 === 0 ? "MB/s" : "KB/s";
    }
};

const onSpeedUnitChange = (newUnit) => {
    // 仅切换显示单位与步进，底层 speedLimitKb 保持不变从而自动完成等值换算
    settingStore.speedLimitUnit = newUnit;
};

const openAppLogDirectory = async () => {
    try {
        const logDirPath = await appLogDir();
        await openPath(logDirPath);
    } catch (e) {
        console.error("无法打开日志目录:", e);
    }
};

// 从 GitHub API 获取指定版本的发布信息
const fetchReleaseInfo = async (ver) => {
    try {
        const resp = await fetch(
            `https://api.github.com/repos/Colzry/m3u8-downloader/releases/tags/v${ver}`,
        );
        if (!resp.ok) return null;
        const data = await resp.json();
        return {
            body: data.body || "",
            date: data.published_at ? data.published_at.split("T")[0] : "",
        };
    } catch {
        return null;
    }
};

const updateModalVisible = ref(false);
const updateProgress = ref(0);
const updateModalStatus = ref("idle"); // "idle" | "checking" | "confirm" | "downloading" | "ready" | "failed" | "latest"

// 用于保存检查到的更新对象（shallowRef 避免 Proxy 破坏 Tauri Resource 私有字段）
const currentUpdate = shallowRef(null);
// 当前版本的发布信息（latest 状态下展示）
const currentVersionInfo = ref(null);
// 新版本的发布信息（confirm 状态下展示，从 GitHub API 拉取）
const newVersionInfo = ref(null);
// 用于取消下载
const downloadCancelled = ref(false);
// 用于取消检查更新
let checkAbortController = null;

// 轻量级 HTML 净化：移除危险标签与内联事件/脚本协议
const sanitizeHtml = (html) => {
    const doc = new DOMParser().parseFromString(html || "", "text/html");
    const blockedTags = ["script", "iframe", "object", "embed", "style", "link", "meta"];
    blockedTags.forEach((tag) => {
        doc.querySelectorAll(tag).forEach((el) => el.remove());
    });
    doc.querySelectorAll("*").forEach((el) => {
        for (const attr of Array.from(el.attributes)) {
            const name = attr.name.toLowerCase();
            const val = attr.value.trim().toLowerCase();
            if (name.startsWith("on") || ((name === "href" || name === "src") && (val.startsWith("javascript:") || val.startsWith("vbscript:")))) {
                el.removeAttribute(attr.name);
            }
        }
    });
    return doc.body.innerHTML;
};

// Markdown 渲染
const renderedConfirmBody = computed(() => {
    const body = newVersionInfo.value?.body || currentUpdate.value?.body;
    return body ? sanitizeHtml(marked.parse(body)) : "";
});
const renderedLatestBody = computed(() => {
    const body = currentVersionInfo.value?.body;
    return body ? sanitizeHtml(marked.parse(body)) : "";
});

// 点击按钮触发检查更新，Ctrl+点击可触发模拟更新（开发环境测试）
const onCheckUpdateClick = async (event) => {
    updateModalVisible.value = true;
    updateProgress.value = 0;
    updateModalStatus.value = "checking";
    currentUpdate.value = null;
    currentVersionInfo.value = null;
    newVersionInfo.value = null;

    // 创建新的 AbortController
    checkAbortController = new AbortController();
    const signal = checkAbortController.signal;

    try {
        // Ctrl+点击：使用模拟更新（仅开发环境）
        const update =
            import.meta.env.DEV && event.ctrlKey
                ? createMockUpdate()
                : await check();

        // 检查是否已取消
        if (signal.aborted) return;

        if (update) {
            // 发现更新，获取新版本的 GitHub 发布说明并进入等待用户确认状态
            currentUpdate.value = update;
            newVersionInfo.value = await fetchReleaseInfo(update.version);
            // 再次检查是否已取消
            if (signal.aborted) return;
            updateModalStatus.value = "confirm";
        } else {
            // 没有更新，获取当前版本的发布信息
            currentVersionInfo.value = await fetchReleaseInfo(version);
            // 再次检查是否已取消
            if (signal.aborted) return;
            updateModalStatus.value = "latest";
        }
    } catch (e) {
        if (signal.aborted) return;
        currentVersionInfo.value = { error: String(e) };
        updateModalStatus.value = "failed";
    }
};

// 取消检查更新
const cancelCheckUpdate = () => {
    checkAbortController?.abort();
    updateModalVisible.value = false;
};

// 用户确认下载更新（仅下载，不安装，等待用户确认重启）
const confirmUpdate = async () => {
    if (!currentUpdate.value) return;

    downloadCancelled.value = false;
    updateModalStatus.value = "downloading";
    updateProgress.value = 0;

    let downloadedBytes = 0;
    let contentLength = 0;

    try {
        // 只下载，不安装，避免下载完自动重启。
        // 下载的数据会保存在 currentUpdate 实例上，install 时直接使用。
        await currentUpdate.value.download((event) => {
            // 每个进度回调都检查是否已取消
            if (downloadCancelled.value) return;

            switch (event.event) {
                case "Started":
                    contentLength = event.data.contentLength;
                    break;
                case "Progress":
                    downloadedBytes += event.data.chunkLength;
                    if (contentLength > 0) {
                        updateProgress.value = Math.round(
                            (downloadedBytes / contentLength) * 100,
                        );
                    }
                    break;
                case "Finished":
                    updateProgress.value = 100;
                    break;
            }
        });

        // 如果已被取消，不进入 ready 状态
        if (downloadCancelled.value) return;

        // 下载完成，等待用户决定何时安装
        updateModalStatus.value = "ready";
    } catch (e) {
        // 如果是用户主动取消，不显示错误
        if (downloadCancelled.value) return;

        currentVersionInfo.value = { error: String(e) };
        updateModalStatus.value = "failed";
    }
};

// 取消下载更新
const cancelUpdateDownload = async () => {
    downloadCancelled.value = true;
    try {
        await currentUpdate.value?.close();
    } catch (_) {
        // 忽略关闭错误
    }
    updateModalVisible.value = false;
};

// 统一关闭检查更新弹窗（检查中/下载中会同步取消对应操作）
const handleCloseUpdateModal = () => {
    if (updateModalStatus.value === "checking") {
        cancelCheckUpdate();
        return;
    }
    if (updateModalStatus.value === "downloading") {
        cancelUpdateDownload();
        return;
    }
    updateModalVisible.value = false;
};

// 用户选择稍后重启：先安装，但不主动重启
// Windows 下安装程序会接管并自动重启应用；macOS/Linux 下更新文件会立即替换，下次启动生效
const installLater = async () => {
    if (!currentUpdate.value) {
        updateModalVisible.value = false;
        return;
    }

    updateModalVisible.value = false;
    try {
        await currentUpdate.value.install();
    } catch (e) {
        console.error("安装更新失败:", e);
        currentVersionInfo.value = { error: String(e) };
        updateModalStatus.value = "failed";
        updateModalVisible.value = true;
    }
};

// 用户选择立即重启（先安装再重启）
const restartApp = async () => {
    if (!currentUpdate.value) return;

    try {
        await currentUpdate.value.install();
    } catch (e) {
        console.error("安装更新失败:", e);
        currentVersionInfo.value = { error: String(e) };
        updateModalStatus.value = "failed";
        return;
    }

    // Windows 下 install 会直接退出进程并交由安装程序重启，不会执行到这里
    try {
        await relaunch();
    } catch (e) {
        console.error("重启应用失败:", e);
        currentVersionInfo.value = {
            error: `更新已安装，但自动重启失败，请手动重启应用。${String(e)}`,
        };
        updateModalStatus.value = "failed";
    }
};
</script>

<template>
    <div class="setting-page">
        <page-header title="软件设置" />

        <main-wrapper>
            <div class="base-setting set-wrap">
                <div class="b-title title">基本设置</div>
                <div class="set-items-wrap">
                    <div class="set-item">
                        <div class="set-label">
                            <div>下载目录</div>
                        </div>
                        <div class="set-value">
                            <n-tooltip
                                trigger="hover"
                                :disabled="!settingStore.downloadPath"
                            >
                                <template #trigger>
                                    <button
                                        type="button"
                                        class="dir-picker-btn"
                                        style="max-width: 350px"
                                        @click="selectFolder"
                                    >
                                        <FolderOpen
                                            :size="15"
                                            :stroke-width="2"
                                            class="dir-picker-icon"
                                        />
                                        <span class="dir-picker-text">
                                            {{
                                                settingStore.downloadPath ||
                                                "点击选择下载文件夹"
                                            }}
                                        </span>
                                    </button>
                                </template>
                                {{ settingStore.downloadPath }}
                            </n-tooltip>
                        </div>
                    </div>

                    <div class="set-item">
                        <div class="set-label">
                            <div>删除已下载同时删除原文件</div>
                        </div>
                        <div class="set-value">
                            <n-switch
                                size="small"
                                v-model:value="settingStore.isDeleteDownloadFile"
                            />
                        </div>
                    </div>

                    <div class="set-item">
                        <div class="set-label">
                            <div>下载完成时弹出通知</div>
                        </div>
                        <div class="set-value">
                            <n-switch
                                size="small"
                                v-model:value="settingStore.enableNotification"
                            />
                        </div>
                    </div>

                    <div class="set-item">
                        <div class="set-label">
                            <div>关闭主窗口</div>
                        </div>
                        <div class="set-value">
                            <n-radio-group
                                v-model:value="settingStore.minimizeOnClose"
                                name="closeTheWindow"
                            >
                                <n-space>
                                    <n-radio :value="false">退出程序</n-radio>
                                    <n-radio :value="true">最小化</n-radio>
                                </n-space>
                            </n-radio-group>
                        </div>
                    </div>
                </div>
            </div>

            <div class="download-setting set-wrap">
                <div class="d-title title">下载设置</div>
                <div class="set-items-wrap">
                    <div class="set-item">
                        <div class="set-label">最大同时下载数</div>
                        <div class="set-value">
                            <n-input-number
                                size="small"
                                style="max-width: 100px"
                                v-model:value="settingStore.downloadCount"
                                placeholder="下载数"
                                :min="1"
                                :max="settingStore.physicalCores * 2"
                            />
                        </div>
                    </div>
                    <div class="set-item">
                        <div class="set-label">单个下载线程数</div>
                        <div class="set-value">
                            <n-input-number
                                size="small"
                                style="max-width: 100px"
                                v-model:value="settingStore.threadCount"
                                placeholder="线程数"
                                :min="1"
                                :max="settingStore.logicalCores * 8"
                            />
                        </div>
                    </div>
                    <div class="set-item">
                        <div class="set-label">最大同时合并数</div>
                        <div class="set-value">
                            <n-input-number
                                size="small"
                                style="max-width: 100px"
                                v-model:value="settingStore.mergeCount"
                                placeholder="合并数"
                                :min="1"
                                :max="8"
                            />
                            <n-tooltip trigger="hover">
                                <template #trigger>
                                    <n-icon
                                        size="1.2rem"
                                        style="cursor: pointer; margin-left: 5px"
                                    >
                                        <HelpCircleOutline />
                                    </n-icon>
                                </template>
                                <span>限制同时执行 FFmpeg 合并的任务数量，防止高并发合并打满磁盘 I/O</span>
                            </n-tooltip>
                        </div>
                    </div>
                    <div class="set-item">
                        <div class="set-label">单任务下载限速</div>
                        <div class="set-value" style="gap: 8px; flex-wrap: wrap">
                            <n-select
                                size="small"
                                style="width: 140px"
                                :value="speedPresetValue"
                                :options="SPEED_LIMIT_PRESETS"
                                @update:value="onSpeedPresetChange"
                            />
                            <template v-if="speedPresetValue === 'custom'">
                                <n-input-number
                                    size="small"
                                    style="width: 130px"
                                    v-model:value="customSpeedInput"
                                    placeholder="输入限速值"
                                    :min="0"
                                    :precision="settingStore.speedLimitUnit === 'MB/s' ? 2 : 0"
                                    :step="settingStore.speedLimitUnit === 'MB/s' ? 0.5 : 128"
                                />
                                <n-select
                                    size="small"
                                    style="width: 90px"
                                    :value="settingStore.speedLimitUnit"
                                    :options="SPEED_UNIT_OPTIONS"
                                    @update:value="onSpeedUnitChange"
                                />
                            </template>
                            <n-tooltip trigger="hover">
                                <template #trigger>
                                    <n-icon
                                        size="1.2rem"
                                        style="cursor: pointer; margin-left: 2px"
                                    >
                                        <HelpCircleOutline />
                                    </n-icon>
                                </template>
                                <span>设置单任务总带宽上限（支持常用预设或自定义 KB/s、MB/s，0 表示不限速）</span>
                            </n-tooltip>
                        </div>
                    </div>
                    <div class="set-item">
                        <div class="set-label">默认输出格式</div>
                        <div class="set-value">
                            <n-select
                                size="small"
                                style="max-width: 220px"
                                v-model:value="settingStore.outputFormat"
                                :options="OUTPUT_FORMAT_OPTIONS"
                            />
                        </div>
                    </div>
                    <div class="set-item">
                        <div class="set-label">
                            <div>下载失败自动重试</div>
                        </div>
                        <div class="set-value">
                            <n-switch
                                size="small"
                                v-model:value="settingStore.autoRetryDownload"
                            />
                            <n-tooltip trigger="hover">
                                <template #trigger>
                                    <n-icon
                                        size="1.2rem"
                                        style="cursor: pointer; margin-left: 5px"
                                    >
                                        <HelpCircleOutline />
                                    </n-icon>
                                </template>
                                <span
                                    >开启后，若一轮下载结束仍有分片缺失，会自动重试整轮下载，直到全部分片完成或手动取消；关闭时单分片退避重试结束后即按失败结束。默认关闭。</span
                                >
                            </n-tooltip>
                        </div>
                    </div>
                    <div class="set-item">
                        <div class="set-label">
                            <div>深链自动下载</div>
                        </div>
                        <div class="set-value">
                            <n-switch
                                size="small"
                                v-model:value="settingStore.deepLinkAutoDownload"
                            />
                            <n-tooltip trigger="hover">
                                <template #trigger>
                                    <n-icon
                                        size="1.2rem"
                                        style="cursor: pointer; margin-left: 5px"
                                    >
                                        <HelpCircleOutline />
                                    </n-icon>
                                </template>
                                <span
                                    >关闭时，打开 m3u8dl://
                                    链接会弹出新建下载界面供确认</span
                                >
                            </n-tooltip>
                        </div>
                    </div>
                    <div class="set-item">
                        <div class="set-label">
                            <div>网络代理</div>
                        </div>
                        <div class="set-value">
                            <n-input
                                size="small"
                                style="max-width: 350px"
                                clearable
                                v-model:value="settingStore.proxyUrl"
                                placeholder="留空直连，如 http://127.0.0.1:7890 或 socks5://127.0.0.1:1080"
                            />
                            <n-tooltip trigger="hover">
                                <template #trigger>
                                    <n-icon
                                        size="1.2rem"
                                        style="cursor: pointer; margin-left: 5px"
                                    >
                                        <HelpCircleOutline />
                                    </n-icon>
                                </template>
                                <span
                                    >用于流解析与分片下载，支持 HTTP / HTTPS / SOCKS5 代理，留空则直连</span
                                >
                            </n-tooltip>
                        </div>
                    </div>
                </div>
            </div>

            <div class="version set-wrap">
                <div class="o-title title">版本</div>
                <div class="set-items-wrap">
                    <div class="set-item">
                        <div class="set-label">当前版本</div>
                        <div class="set-value">
                            <div class="version">{{ version }}</div>
                            <div class="check-update" style="margin-left: 10px">
                                <n-button
                                    ghost
                                    size="small"
                                    @click="onCheckUpdateClick"
                                >
                                    检查更新
                                </n-button>
                            </div>
                            <n-tooltip trigger="hover">
                                <template #trigger>
                                    <n-icon
                                        size="1.2rem"
                                        style="cursor: pointer; margin-left: 5px"
                                    >
                                        <HelpCircleOutline />
                                    </n-icon>
                                </template>
                                <span>若更新失败可点击下面发布地址去下载安装</span>
                            </n-tooltip>
                        </div>
                    </div>
                    <div class="set-item">
                        <div class="set-label">发布地址</div>
                        <div
                            class="set-value url"
                            @click="
                                openUrl(
                                    'https://github.com/Colzry/m3u8-downloader/releases',
                                )
                            "
                        >
                            https://github.com/Colzry/m3u8-downloader/releases
                        </div>
                    </div>
                </div>
            </div>

            <div class="other-setting set-wrap">
                <div class="o-title title">其他</div>
                <div class="set-items-wrap">
                    <div class="set-item">
                        <div class="set-label">
                            <div class="select-dir" @click="openAppLogDirectory">
                                打开日志目录
                            </div>
                        </div>
                        <div class="set-value">
                            <div style="margin-right: 5px; font: 1rem weight">
                                日志级别
                            </div>
                            <n-select
                                size="small"
                                style="max-width: 100px; margin-left: 5px"
                                v-model:value="settingStore.logLevel"
                                :options="LOG_LEVEL_OPTIONS"
                                placeholder="日志级别"
                            />
                            <n-tooltip trigger="hover">
                                <template #trigger>
                                    <n-icon
                                        size="1.2rem"
                                        style="cursor: pointer; margin-left: 5px"
                                    >
                                        <HelpCircleOutline />
                                    </n-icon>
                                </template>
                                <span>该设置需要重启程序后生效</span>
                            </n-tooltip>
                        </div>
                    </div>
                </div>
            </div>
        </main-wrapper>
    </div>

    <n-modal
        v-model:show="updateModalVisible"
        :show-header="false"
        :mask-closable="
            updateModalStatus !== 'checking' &&
            updateModalStatus !== 'downloading'
        "
        :closable="false"
        :show-footer="false"
        :style="{
            width: '520px',
            borderRadius: '12px',
            overflow: 'hidden',
        }"
        :mask-style="{ backgroundColor: 'rgba(0,0,0,0.4)' }"
    >
        <div class="update-container">
            <!-- 头部 -->
            <div class="update-header">
                <div class="update-header-left">
                    <n-icon :size="20" color="#fff">
                        <CloudDownloadOutline />
                    </n-icon>
                    <span class="update-header-title">检查更新</span>
                </div>
                <button
                    type="button"
                    class="update-close-btn"
                    aria-label="关闭"
                    @click="handleCloseUpdateModal"
                >
                    <X :size="18" :stroke-width="2" />
                </button>
            </div>

            <!-- 内容区 -->
            <div class="update-body">
                <!-- 检查中 -->
                <div
                    v-if="updateModalStatus === 'checking'"
                    class="update-center"
                >
                    <n-spin size="40" />
                    <p class="update-tip">正在检查更新，请稍候...</p>
                    <n-button size="small" @click="cancelCheckUpdate"
                        >取消</n-button
                    >
                </div>

                <!-- 发现新版本 -->
                <template
                    v-if="updateModalStatus === 'confirm' && currentUpdate"
                >
                    <div class="update-version-row">
                        <div class="version-badge old">
                            v{{ currentUpdate.currentVersion }}
                        </div>
                        <n-icon :size="18" color="#999" style="margin: 0 8px">
                            <RefreshOutline />
                        </n-icon>
                        <div class="version-badge new">
                            v{{ currentUpdate.version }}
                        </div>
                    </div>
                    <div
                        v-if="newVersionInfo?.date || currentUpdate.date"
                        class="update-date"
                    >
                        发布于 {{ newVersionInfo?.date || currentUpdate.date }}
                    </div>
                    <div
                        v-if="newVersionInfo?.body || currentUpdate.body"
                        class="release-body"
                        v-html="renderedConfirmBody"
                    ></div>
                    <div class="update-actions">
                        <n-button @click="updateModalVisible = false"
                            >稍后再说</n-button
                        >
                        <n-button type="primary" @click="confirmUpdate">
                            立即更新
                        </n-button>
                    </div>
                </template>

                <!-- 已是最新版本 -->
                <template v-if="updateModalStatus === 'latest'">
                    <div class="update-center">
                        <n-icon :size="48" color="#18a058">
                            <CheckmarkCircleOutline />
                        </n-icon>
                        <p class="update-success-title">当前已是最新版本</p>
                        <p class="update-success-sub">v{{ version }}</p>
                    </div>
                    <div
                        v-if="currentVersionInfo?.date"
                        class="update-date"
                        style="text-align: center; margin-top: 4px"
                    >
                        发布于 {{ currentVersionInfo.date }}
                    </div>
                    <div
                        v-if="currentVersionInfo?.body"
                        class="release-body"
                        v-html="renderedLatestBody"
                    ></div>
                </template>

                <!-- 下载中 -->
                <template v-if="updateModalStatus === 'downloading'">
                    <div class="update-center">
                        <p class="update-tip">
                            正在下载更新 v{{ currentUpdate?.version }}...
                        </p>
                        <n-progress
                            :percentage="updateProgress"
                            :show-indicator="true"
                            type="line"
                            processing
                            style="width: 100%; margin: 12px 0"
                        />
                        <n-button size="small" @click="cancelUpdateDownload"
                            >取消下载</n-button
                        >
                    </div>
                </template>

                <!-- 下载完成 -->
                <template v-if="updateModalStatus === 'ready'">
                    <div class="update-center">
                        <n-icon :size="48" color="#18a058">
                            <CheckmarkCircleOutline />
                        </n-icon>
                        <p class="update-success-title">更新已准备就绪</p>
                        <p class="update-success-sub">
                            {{
                                isWindows
                                    ? "点击立即重启将自动安装并重启应用"
                                    : "重启应用即可完成更新"
                            }}
                        </p>
                    </div>
                    <div class="update-actions">
                        <n-button v-if="!isWindows" @click="installLater">
                            稍后重启
                        </n-button>
                        <n-button type="primary" @click="restartApp">
                            立即重启
                        </n-button>
                    </div>
                </template>

                <!-- 失败 -->
                <template v-if="updateModalStatus === 'failed'">
                    <div class="update-center">
                        <n-icon :size="48" color="#d03050">
                            <CloseCircleOutline />
                        </n-icon>
                        <p class="update-error-title">检查更新失败</p>
                        <p
                            v-if="currentVersionInfo?.error"
                            class="update-error-detail"
                        >
                            {{ currentVersionInfo.error }}
                        </p>
                    </div>
                    <div class="update-actions">
                        <n-button
                            type="primary"
                            @click="onCheckUpdateClick($event)"
                            >重试</n-button
                        >
                    </div>
                </template>
            </div>
        </div>
    </n-modal>
</template>

<style scoped lang="less">
.setting-page {
    height: 100%;
    overflow-y: auto;
    scrollbar-width: none; // Firefox
    -ms-overflow-style: none; // IE / Edge

    &::-webkit-scrollbar {
        display: none; // Chrome / Safari / Tauri WebView
    }

    :deep(*) {
        scrollbar-width: none;
        -ms-overflow-style: none;

        &::-webkit-scrollbar {
            display: none;
        }
    }
}

/* 原有样式保持不变 */
.set-wrap {
    width: 100%;
    padding: 10px;
    font-size: 0.9rem;
    border-radius: 5px;
    background-color: #fff;
    &:not(:last-child) {
        margin-bottom: 1rem;
    }
    .title {
        position: relative;
        padding-left: 10px;
        line-height: 1.1rem;
        &::before {
            content: "";
            position: absolute;
            left: 0;
            top: 0;
            width: 3px;
            height: 100%;
            background-color: #1ba059;
        }
    }

    .set-items-wrap {
        .set-item {
            margin-top: 20px;
            display: flex;
            align-items: center;
            .set-label {
                margin-left: 10px;
                flex: 3 1 0;
                color: #1f1f1f;
                .select-dir {
                    display: inline-block;
                    padding: 8px;
                    border: 1px solid #e2e2e2;
                    cursor: pointer;
                    border-radius: 5px;
                    transition: all 0.4s;
                    &:hover {
                        color: #18a058;
                        border-color: #18a058;
                    }
                }
            }
            .set-value {
                display: flex;
                align-items: center;
                flex: 7 1 0;
                min-width: 0;
                .dir-picker-btn {
                    display: inline-flex;
                    align-items: center;
                    gap: 8px;
                    width: 100%;
                    padding: 6px 10px;
                    border: 1px solid #e0e0e6;
                    border-radius: 4px;
                    background-color: #fff;
                    color: #333;
                    font-size: 0.85rem;
                    cursor: pointer;
                    text-align: left;
                    transition: border-color 0.2s, color 0.2s, background-color 0.2s;
                    &:hover {
                        border-color: #18a058;
                        color: #18a058;
                        background-color: rgba(24, 160, 88, 0.04);
                    }
                    .dir-picker-icon {
                        flex-shrink: 0;
                    }
                    .dir-picker-text {
                        overflow: hidden;
                        text-overflow: ellipsis;
                        white-space: nowrap;
                    }
                }
            }
            .url {
                cursor: pointer;
                transition: all 0.2s;
                &:hover {
                    color: #18a058;
                    text-decoration: underline;
                }
            }
        }
    }
}

.release-body {
    max-height: 240px;
    overflow-y: auto;
    padding: 12px 16px;
    background: #f8f8f8;
    border-radius: 8px;
    font-size: 0.85rem;
    color: #444;
    line-height: 1.7;
    margin-top: 12px;

    :deep(h1),
    :deep(h2),
    :deep(h3),
    :deep(h4) {
        margin: 12px 0 6px;
        font-weight: 600;
        color: #333;
    }
    :deep(h1) {
        font-size: 1.15rem;
    }
    :deep(h2) {
        font-size: 1.05rem;
    }
    :deep(h3) {
        font-size: 0.95rem;
    }

    :deep(p) {
        margin: 4px 0;
    }

    :deep(ul),
    :deep(ol) {
        padding-left: 1.4em;
        margin: 4px 0;
        list-style-position: outside;
    }

    :deep(ul) {
        list-style-type: disc;
    }

    :deep(ol) {
        list-style-type: decimal;
    }

    :deep(li) {
        margin: 2px 0;
        display: list-item;
    }

    :deep(code) {
        padding: 1px 5px;
        background: #e8e8e8;
        border-radius: 3px;
        font-size: 0.82rem;
    }

    :deep(pre) {
        margin: 8px 0;
        padding: 10px;
        background: #2d2d2d;
        color: #ccc;
        border-radius: 5px;
        overflow-x: auto;
        code {
            background: none;
            padding: 0;
            color: inherit;
        }
    }

    :deep(a) {
        color: #18a058;
        text-decoration: none;
        &:hover {
            text-decoration: underline;
        }
    }

    :deep(hr) {
        margin: 10px 0;
        border: none;
        border-top: 1px solid #ddd;
    }
}

// 更新弹窗样式
.update-container {
    background: #fff;
    border-radius: 12px;
    overflow: hidden;
}

.update-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: 12px 16px 12px 20px;
    background: linear-gradient(135deg, #18a058, #1ba059);

    &-left {
        display: flex;
        align-items: center;
        gap: 8px;
    }

    &-title {
        font-size: 1rem;
        font-weight: 600;
        color: #fff;
    }

    .update-close-btn {
        display: inline-flex;
        align-items: center;
        justify-content: center;
        width: 28px;
        height: 28px;
        padding: 0;
        border: none;
        border-radius: 6px;
        background: transparent;
        color: rgba(255, 255, 255, 0.9);
        cursor: pointer;
        transition: background-color 0.2s, color 0.2s;

        &:hover {
            background-color: rgba(255, 255, 255, 0.2);
            color: #fff;
        }
    }
}

.update-body {
    padding: 24px;
}

.update-center {
    display: flex;
    flex-direction: column;
    align-items: center;
    padding: 16px 0 8px;
}

.update-tip {
    margin: 16px 0 12px;
    font-size: 0.95rem;
    color: #555;
}

.update-version-row {
    display: flex;
    align-items: center;
    justify-content: center;
    margin-bottom: 8px;
}

.version-badge {
    display: inline-block;
    padding: 4px 14px;
    border-radius: 20px;
    font-size: 0.9rem;
    font-weight: 600;

    &.old {
        background: #f0f0f0;
        color: #888;
    }

    &.new {
        background: #e8f5e9;
        color: #18a058;
    }
}

.update-date {
    text-align: center;
    font-size: 0.82rem;
    color: #999;
    margin-bottom: 4px;
}

.update-success-title {
    margin: 12px 0 4px;
    font-size: 1.05rem;
    font-weight: 600;
    color: #333;
}

.update-success-sub {
    font-size: 0.88rem;
    color: #888;
    margin: 0;
}

.update-error-title {
    margin: 12px 0 4px;
    font-size: 1.05rem;
    font-weight: 600;
    color: #d03050;
}

.update-error-detail {
    font-size: 0.82rem;
    color: #999;
    margin: 4px 0 0;
    max-width: 100%;
    word-break: break-all;
    text-align: center;
}

.update-actions {
    display: flex;
    justify-content: flex-end;
    gap: 10px;
    margin-top: 20px;
    padding-top: 16px;
    border-top: 1px solid #f0f0f0;
}
</style>