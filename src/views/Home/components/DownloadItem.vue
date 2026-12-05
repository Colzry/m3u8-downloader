<script setup>
import { useModal, useMessage, NCheckbox } from "naive-ui";
import { throttle } from "lodash";
import { computed, h, ref } from "vue";
import { useDownloadingStore } from "@/store/DownloadingStore.js";
import { useDownloadedStore } from "@/store/DownloadedStore.js";
import { useSettingStore } from "@/store/SettingStore.js";
import {
    Trash2,
    Download,
    Play,
    RotateCcw,
    RefreshCw,
    Combine,
    CircleStop,
    Pause,
    X,
    FolderOpen,
} from "@lucide/vue";

const message = useMessage();
const props = defineProps({
    id: {
        type: String,
        required: true,
    },
    title: {
        type: String,
        required: true,
    },
    progress: {
        type: Number,
        required: true,
    },
    isMerged: {
        type: Boolean,
        default: false,
    },
    status: {
        type: Number,
        default: 0,
    },
    url: {
        type: String,
        default: "",
    },
    speed: {
        type: String,
        default: "0 KB/s",
    },
    errorMessage: {
        type: String,
        default: "",
    },
    selected: {
        type: Boolean,
        default: false,
    },
});

const downloadingStore = useDownloadingStore();
const downloadedStore = useDownloadedStore();
const settingStore = useSettingStore();

const emit = defineEmits(["select"]);

const handleCheckboxChange = (checked) => {
    emit("select", props.id, checked);
};

// 高频实时状态（未触发持久化）优先展示
const liveStat = computed(() => downloadingStore.liveStats[props.id] || null);
const displayProgress = computed(
    () => liveStat.value?.progress ?? props.progress ?? 0,
);
const displaySpeed = computed(
    () => liveStat.value?.speed ?? props.speed ?? "0 KB/s",
);
const isLiveRecording = computed(() => Boolean(liveStat.value?.isLive));
const details = computed(() => liveStat.value?.details || null);

const formatBytes = (bytes) => {
    if (!bytes || bytes <= 0) return "0 B";
    if (bytes < 1024) return `${bytes} B`;
    if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
    if (bytes < 1024 * 1024 * 1024)
        return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
    return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
};

const formatDuration = (secs) => {
    if (!Number.isFinite(secs) || secs <= 0) return "";
    const s = Math.round(secs);
    if (s < 60) return `${s}s`;
    const m = Math.floor(s / 60);
    const remS = s % 60;
    if (m < 60) return `${m}m${remS}s`;
    const h = Math.floor(m / 60);
    const remM = m % 60;
    return `${h}h${remM}m`;
};

const chunkText = computed(() => {
    if (!details.value) return "";
    const { chunks, total_chunks, downloaded, total_bytes } = details.value;
    if (isLiveRecording.value) {
        const sizeText = downloaded > 0 ? ` · ${formatBytes(downloaded)}` : "";
        return `已录 ${chunks} 片${sizeText}`;
    }
    const sizeText =
        total_bytes > 0
            ? ` · ${formatBytes(downloaded)}/${formatBytes(total_bytes)}`
            : downloaded > 0
              ? ` · ${formatBytes(downloaded)}`
              : "";
    return `${chunks}/${total_chunks}${sizeText}`;
});

const etaText = computed(() => {
    if (isLiveRecording.value) return "";
    const secs = liveStat.value?.etaSeconds;
    if (typeof secs === "number" && secs > 0) {
        const eta = formatDuration(secs);
        return eta ? `约 ${eta}` : "";
    }
    return "";
});

// 强制合并
const forceMerge = throttle(
    async () => {
        await downloadingStore.forceMerge(props.id);
    },
    3000,
    { leading: true, trailing: false },
);

// 停止直播录制并合并
const stopLiveAndMerge = throttle(
    async () => {
        message.info("正在收尾当前分片并准备合并...");
        await downloadingStore.stopLiveAndMerge(props.id);
    },
    2000,
    { leading: true, trailing: false },
);

// 取消下载（保留临时目录）
const cancelTask = throttle(
    async () => {
        await downloadingStore.cancelDownload(props.id);
        message.success("已取消");
    },
    1500,
    { leading: true, trailing: false },
);

// 继续下载（断点续传）
const continueTask = throttle(
    () => {
        message.success("开始下载");
        downloadingStore.continueDownload(props.id);
    },
    1500,
    { leading: true, trailing: false },
);

// 刷新链接续传弹窗（应对带过期 Token 的 M3U8 地址）
const showRefreshModal = ref(false);
const refreshedUrl = ref("");
const openRefreshModal = () => {
    refreshedUrl.value = props.url || "";
    showRefreshModal.value = true;
};
const confirmRefreshContinue = () => {
    const targetUrl = refreshedUrl.value?.trim();
    if (!targetUrl) {
        message.warning("请输入有效的 M3U8 地址");
        return;
    }
    showRefreshModal.value = false;
    message.success("正在刷新播放列表并继续下载");
    downloadingStore.continueDownload(props.id, {
        url: targetUrl,
        refreshPlaylist: true,
    });
};

// 开始下载
const startTask = throttle(
    () => {
        message.success("开始下载");
        downloadingStore.startDownload(props.id);
    },
    1500,
    { leading: true, trailing: false },
);

// 删除任务（清理临时目录）
const deleteTask = throttle(
    async () => {
        await downloadingStore.removeItem(props.id);
        message.success("删除成功");
    },
    1500,
    { leading: true, trailing: false },
);

// 删除已下载
const modal = useModal();
const deleteDownloaded = async () => {
    const isDeleteDownloadFile = settingStore.isDeleteDownloadFile;
    const deleteFileRef = ref(isDeleteDownloadFile);
    modal.create({
        preset: "dialog",
        type: "warning",
        draggable: true,
        title: "警告",
        positiveText: "确定",
        negativeText: "取消",

        content: () => {
            return h("div", null, [
                h("div", { style: "margin: 12px 0;" }, "你确定要删除吗？"),
                h(NCheckbox, {
                    checked: deleteFileRef.value,
                    "onUpdate:checked": (v) => {
                        deleteFileRef.value = v;
                    },
                    label: "是否删除原文件 (本地磁盘文件)",
                }),
            ]);
        },
        onPositiveClick: async () => {
            await downloadedStore.removeItem(props.id, deleteFileRef.value);
            message.success("删除成功");
        },
    });
};
</script>

<template>
    <div class="item-ctr">
        <div class="check-wrap">
            <n-checkbox
                :checked="selected"
                @update-checked="handleCheckboxChange"
            />
        </div>
        <div class="info-wrap">
            <div class="item-top">
                <div class="title-wrap">
                    <span class="title text-ellipsis">{{ title }}</span>
                    <span
                        v-if="!isMerged && status === 2 && isLiveRecording"
                        class="live-badge"
                    >
                        ● 直播录制
                    </span>
                </div>
                <div class="operation-wrap">
                    <!-- 删除未合并任务 -->
                    <n-popconfirm
                        positive-text="确认"
                        negative-text="取消"
                        @positive-click="deleteTask"
                        v-if="!isMerged"
                    >
                        <template #trigger>
                            <span class="opera-trigger">
                                <n-tooltip trigger="hover">
                                    <template #trigger>
                                        <button
                                            type="button"
                                            class="opera-btn opera-btn--danger"
                                            aria-label="删除"
                                        >
                                            <Trash2 :size="15" :stroke-width="2" />
                                        </button>
                                    </template>
                                    删除
                                </n-tooltip>
                            </span>
                        </template>
                        你确认要删除吗？
                    </n-popconfirm>
                    <!-- 删除已下载任务 -->
                    <n-tooltip v-if="isMerged && status === 5" trigger="hover">
                        <template #trigger>
                            <button
                                type="button"
                                class="opera-btn opera-btn--danger"
                                aria-label="删除"
                                @click="deleteDownloaded"
                            >
                                <Trash2 :size="15" :stroke-width="2" />
                            </button>
                        </template>
                        删除
                    </n-tooltip>
                    <!-- 未下载过：开始下载 -->
                    <n-tooltip v-if="!isMerged && status === 10" trigger="hover">
                        <template #trigger>
                            <button
                                type="button"
                                class="opera-btn"
                                aria-label="开始下载"
                                @click="startTask"
                            >
                                <Download :size="15" :stroke-width="2" />
                            </button>
                        </template>
                        开始下载
                    </n-tooltip>
                    <!-- 已取消 / 下载失败：继续下载 / 重试下载 -->
                    <n-tooltip
                        v-if="!isMerged && (status === 0 || status === 401)"
                        trigger="hover"
                    >
                        <template #trigger>
                            <button
                                type="button"
                                class="opera-btn"
                                :aria-label="status === 401 ? '重试下载' : '继续下载'"
                                @click="continueTask"
                            >
                                <RotateCcw
                                    v-if="status === 401"
                                    :size="15"
                                    :stroke-width="2"
                                />
                                <Play v-else :size="15" :stroke-width="2" />
                            </button>
                        </template>
                        {{ status === 401 ? "重试下载" : "继续下载" }}
                    </n-tooltip>
                    <!-- 刷新链接续传 -->
                    <n-tooltip
                        v-if="!isMerged && (status === 0 || status === 401)"
                        trigger="hover"
                    >
                        <template #trigger>
                            <button
                                type="button"
                                class="opera-btn opera-btn--warn"
                                aria-label="刷新续传"
                                @click="openRefreshModal"
                            >
                                <RefreshCw :size="15" :stroke-width="2" />
                            </button>
                        </template>
                        刷新续传
                    </n-tooltip>
                    <!-- 已取消 / 下载失败：强制合并 -->
                    <n-popconfirm
                        positive-text="确认"
                        negative-text="取消"
                        @positive-click="forceMerge"
                        v-if="
                            !isMerged &&
                            (status === 0 || status === 401) &&
                            displayProgress > 0
                        "
                    >
                        <template #trigger>
                            <span class="opera-trigger">
                                <n-tooltip trigger="hover">
                                    <template #trigger>
                                        <button
                                            type="button"
                                            class="opera-btn opera-btn--warn"
                                            aria-label="强制合并"
                                        >
                                            <Combine :size="15" :stroke-width="2" />
                                        </button>
                                    </template>
                                    强制合并
                                </n-tooltip>
                            </span>
                        </template>
                        仅合并已下载的分片，缺失部分将跳过，是否继续？
                    </n-popconfirm>
                    <!-- 合并失败：重新合并 / 重新下载 -->
                    <n-tooltip v-if="!isMerged && status === 400" trigger="hover">
                        <template #trigger>
                            <button
                                type="button"
                                class="opera-btn"
                                aria-label="重新合并"
                                @click="forceMerge"
                            >
                                <Combine :size="15" :stroke-width="2" />
                            </button>
                        </template>
                        重新合并
                    </n-tooltip>
                    <n-tooltip v-if="!isMerged && status === 400" trigger="hover">
                        <template #trigger>
                            <button
                                type="button"
                                class="opera-btn"
                                aria-label="重新下载"
                                @click="continueTask"
                            >
                                <RotateCcw :size="15" :stroke-width="2" />
                            </button>
                        </template>
                        重新下载
                    </n-tooltip>
                    <!-- 等待中：取消等待 -->
                    <n-tooltip v-if="!isMerged && status === 1" trigger="hover">
                        <template #trigger>
                            <button
                                type="button"
                                class="opera-btn opera-btn--warn"
                                aria-label="取消等待"
                                @click="cancelTask"
                            >
                                <X :size="15" :stroke-width="2" />
                            </button>
                        </template>
                        取消等待
                    </n-tooltip>
                    <!-- 下载中：直播显示停止并合并；取消下载；点播显示强制合并 -->
                    <n-popconfirm
                        positive-text="确认"
                        negative-text="取消"
                        @positive-click="stopLiveAndMerge"
                        v-if="!isMerged && status === 2 && isLiveRecording"
                    >
                        <template #trigger>
                            <span class="opera-trigger">
                                <n-tooltip trigger="hover">
                                    <template #trigger>
                                        <button
                                            type="button"
                                            class="opera-btn opera-btn--warn"
                                            aria-label="停止并合并"
                                        >
                                            <CircleStop :size="15" :stroke-width="2" />
                                        </button>
                                    </template>
                                    停止并合并
                                </n-tooltip>
                            </span>
                        </template>
                        将停止拉取直播新分片并立即合并已录制内容，是否继续？
                    </n-popconfirm>
                    <n-tooltip v-if="!isMerged && status === 2" trigger="hover">
                        <template #trigger>
                            <button
                                type="button"
                                class="opera-btn opera-btn--warn"
                                aria-label="取消下载"
                                @click="cancelTask"
                            >
                                <Pause :size="15" :stroke-width="2" />
                            </button>
                        </template>
                        取消下载
                    </n-tooltip>
                    <n-popconfirm
                        positive-text="确认"
                        negative-text="取消"
                        @positive-click="forceMerge"
                        v-if="
                            !isMerged &&
                            status === 2 &&
                            !isLiveRecording &&
                            displayProgress > 0
                        "
                    >
                        <template #trigger>
                            <span class="opera-trigger">
                                <n-tooltip trigger="hover">
                                    <template #trigger>
                                        <button
                                            type="button"
                                            class="opera-btn opera-btn--warn"
                                            aria-label="强制合并"
                                        >
                                            <Combine :size="15" :stroke-width="2" />
                                        </button>
                                    </template>
                                    强制合并
                                </n-tooltip>
                            </span>
                        </template>
                        将取消下载并仅合并已下载的分片，是否继续？
                    </n-popconfirm>
                    <!-- 合并完成：打开所在目录 -->
                    <n-tooltip v-if="isMerged && status === 5" trigger="hover">
                        <template #trigger>
                            <button
                                type="button"
                                class="opera-btn"
                                aria-label="打开"
                                @click="downloadedStore.showFileInExplorer(props.id)"
                            >
                                <FolderOpen :size="15" :stroke-width="2" />
                            </button>
                        </template>
                        打开所在目录
                    </n-tooltip>
                </div>
            </div>
            <div class="progress-wrap" v-if="!isMerged && status === 2">
                <n-progress
                    style="flex: 1; min-width: 120px"
                    type="line"
                    :show-indicator="false"
                    :status="isLiveRecording ? 'warning' : 'success'"
                    :percentage="isLiveRecording ? 100 : displayProgress"
                    processing
                />
                <div class="progress-value" v-if="!isLiveRecording">
                    {{ displayProgress }}%
                </div>
                <div class="meta-text" v-if="chunkText">{{ chunkText }}</div>
                <div class="meta-text eta" v-if="etaText">{{ etaText }}</div>
                <div class="speed tail">
                    {{ displaySpeed }}
                </div>
            </div>
            <div class="completed-warp" v-else>
                <div class="url-warp text-ellipsis">{{ url }}</div>
                <div class="merge-status tail" v-if="status === 3">
                    <span>下载完成</span>
                </div>
                <div class="merge-status tail" v-if="status === 4">
                    <span>正在合并</span>
                    <span class="slash-container">.</span>
                    <span class="slash-rotating">/</span>
                </div>
                <n-tooltip
                    v-if="status === 400 || status === 401"
                    trigger="hover"
                >
                    <template #trigger>
                        <div class="error-status tail">
                            {{ status === 400 ? "合并失败" : "下载失败" }}
                        </div>
                    </template>
                    <span>{{
                        errorMessage ||
                        (status === 400
                            ? "FFmpeg 合并失败，可尝试重新合并"
                            : "下载过程中部分分片失败，可重试或刷新链接续传")
                    }}</span>
                </n-tooltip>
            </div>
        </div>
    </div>

    <n-modal
        v-model:show="showRefreshModal"
        preset="dialog"
        :show-icon="false"
        title="刷新播放列表并续传"
    >
        <div style="margin-bottom: 8px; font-size: 12px; color: #666">
            适用于链接中的签名/Token 已过期但已下载分片仍在本地的情况。留用原地址或粘贴新链接后，将重新拉取分片地址并跳过已完成分片：
        </div>
        <n-input
            v-model:value="refreshedUrl"
            type="textarea"
            :rows="3"
            placeholder="请输入最新的 M3U8 下载地址"
        />
        <template #action>
            <n-button size="small" @click="showRefreshModal = false"
                >取消</n-button
            >
            <n-button
                size="small"
                type="primary"
                @click="confirmRefreshContinue"
                >刷新并续传</n-button
            >
        </template>
    </n-modal>
</template>

<style scoped lang="less">
.text-ellipsis {
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
}

.item-ctr {
    display: flex;
    align-items: center;
    padding: 12px 10px;
    background-color: #faf9f8;
    border-radius: 5px;
    width: 95%;
    min-height: 76px;
    box-sizing: border-box;
    margin: 5px 0;
    .check-wrap {
        margin-right: 8px;
        display: flex;
        align-items: center;
    }
    .info-wrap {
        flex: 1;
        min-width: 0;
        box-sizing: border-box;
        .item-top {
            display: flex;
            align-items: center;
            margin-bottom: 6px;
            justify-content: space-between;
            .title-wrap {
                display: flex;
                align-items: center;
                gap: 8px;
                width: 55%;
                min-width: 0;
                .title {
                    min-width: 0;
                }
                .live-badge {
                    flex-shrink: 0;
                    font-size: 0.7rem;
                    color: #d03050;
                    background: rgba(208, 48, 80, 0.1);
                    padding: 1px 6px;
                    border-radius: 10px;
                }
            }
            .operation-wrap:last-child {
                margin-right: 12px;
            }
            .operation-wrap {
                display: flex;
                flex-direction: row;
                align-items: center;
                gap: 4px;
                flex-shrink: 0;
                white-space: nowrap;
                .opera-trigger {
                    display: inline-flex;
                    align-items: center;
                }
                .opera-btn {
                    display: inline-flex;
                    align-items: center;
                    justify-content: center;
                    width: 26px;
                    height: 26px;
                    padding: 0;
                    border: none;
                    background: transparent;
                    border-radius: 6px;
                    cursor: pointer;
                    color: #666;
                    transition: color 0.2s, background-color 0.2s;
                    &:hover {
                        color: #18a058;
                        background-color: rgba(24, 160, 88, 0.1);
                    }
                    &--warn:hover {
                        color: #f0a020;
                        background-color: rgba(240, 160, 32, 0.12);
                    }
                    &--danger:hover {
                        color: #d03050;
                        background-color: rgba(208, 48, 80, 0.1);
                    }
                }
            }
        }
        .progress-wrap {
            width: 100%;
            display: flex;
            align-items: center;
            gap: 8px;
            font-size: 0.78rem;
            .progress-value {
                min-width: 34px;
                text-align: right;
            }
            .meta-text {
                color: #666;
                white-space: nowrap;
                font-size: 0.74rem;
            }
            .eta {
                color: #18a058;
            }
            .tail {
                min-width: 82px;
                text-align: right;
                white-space: nowrap;
            }
        }
        .completed-warp {
            width: 100%;
            display: flex;
            align-items: center;
            justify-content: space-between;
            .url-warp {
                font-size: 0.8rem;
                line-height: 1.4;
                max-width: 85%;
                font-family: Arial, Helvetica, sans-serif !important;
            }
            .merge-status {
                font-family: sans-serif;
                display: inline-flex;
                align-items: center;
                gap: 2px;
                font-size: 0.8rem;
                margin-right: 5px;
                .slash-container {
                    display: inline-block;
                    width: 10px;
                }
                .slash-rotating {
                    display: inline-block;
                    animation: rotateSlash 1s infinite linear;
                }
                @keyframes rotateSlash {
                    0% {
                        transform: rotate(0deg);
                    }
                    100% {
                        transform: rotate(360deg);
                    }
                }
            }
            .tail {
                min-width: 70px;
                white-space: nowrap;
            }
            .error-status {
                color: #d03050;
                font-size: 0.8rem;
                cursor: help;
                text-align: right;
            }
        }
    }
}
</style>
