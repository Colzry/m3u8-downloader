<script setup>
import PageHeader from "@/views/Home/components/PageHeader.vue";
import HButton from "@/views/Home/components/HButton.vue";
import MainWrapper from "@/views/Home/components/MainWrapper.vue";
import { useDownloadedStore } from "@/store/DownloadedStore";
import { useSettingStore } from "@/store/SettingStore.js";
import DownloadItem from "@/views/Home/components/DownloadItem.vue";
import { openFolder } from "@/utils/fs.js";
import { useModal, useMessage, NCheckbox } from "naive-ui";
import { Trash2 } from "@lucide/vue";

const downloadedStore = useDownloadedStore();
const settingStore = useSettingStore();

// 计算属性
const items = computed(() => downloadedStore.paginatedItems);
const isAllSelected = computed(
    () =>
        downloadedStore.selectedItems.length === downloadedStore.items.length &&
        downloadedStore.selectedItems.length !== 0,
);
const isItemSelected = (id) => downloadedStore.selectedItems.includes(id);

const handleSelectAll = (checked) => {
    if (checked) {
        downloadedStore.selectAll();
    } else {
        downloadedStore.unselectAll();
    }
};

const handleSelectItem = (id, selected) => {
    downloadedStore.toggleItemSelection(id);
};

import { h, ref } from "vue";
const modal = useModal();
const message = useMessage();
const handleDeleteSelected = () => {
    if (downloadedStore.selectedItems.length === 0) {
        message.warning("请先选择需要操作的选项");
        return;
    }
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
            const ids = [...downloadedStore.selectedItems];
            await Promise.all(
                ids.map((id) =>
                    downloadedStore.removeItem(id, deleteFileRef.value),
                ),
            );
            downloadedStore.clearSelectedItems();
            message.success("删除成功");
        },
    });
};

import { getCurrentWindow } from "@tauri-apps/api/window";
let unlisten = null; // 用于清理监听器

// 窗口 resize 事件回调：根据窗口高度动态计算每页条数
const updateAdaptivePageSize = async () => {
    const appWindow = getCurrentWindow();
    const scaleFactor = await appWindow.scaleFactor();
    const physicalSize = await appWindow.innerSize();
    const logicalHeight = physicalSize.height / (scaleFactor || 1);
    const adaptive = Math.max(4, Math.floor((logicalHeight - 230) / 88));
    downloadedStore.setPageSize(adaptive);
};

const handleWindowResized = () => {
    updateAdaptivePageSize();
};

onMounted(async () => {
    await updateAdaptivePageSize();
    const appWindow = getCurrentWindow();
    unlisten = await appWindow.onResized(handleWindowResized);
});

onUnmounted(() => {
    if (unlisten) {
        unlisten(); // 清理监听器
    }
});
</script>

<template>
    <page-header title="下载完成">
        <template #extra>
            <h-button
                label="下载目录"
                @click="openFolder(settingStore.downloadPath)"
            />
        </template>
    </page-header>

    <main-wrapper>
        <div class="list-ctr">
            <div class="empty-ctr" v-if="downloadedStore.items.length === 0">
                <n-empty size="large" description="暂无数据" />
            </div>

            <div class="list-wrap" v-else>
                <div class="multi-choice-ctr">
                    <div class="check-wrap">
                        <n-checkbox
                            :checked="isAllSelected"
                            @update-checked="handleSelectAll"
                            label="全选"
                        />
                    </div>
                    <div class="opera-ctr">
                        <n-tooltip trigger="hover">
                            <template #trigger>
                                <n-button
                                    @click="handleDeleteSelected"
                                    size="small"
                                    type="error"
                                    ghost
                                    aria-label="删除选中"
                                >
                                    <template #icon>
                                        <Trash2 :size="15" :stroke-width="2" />
                                    </template>
                                </n-button>
                            </template>
                            删除选中
                        </n-tooltip>
                    </div>
                </div>
                <download-item
                    v-for="item in items"
                    :key="item.id"
                    :id="item.id"
                    :title="item.title"
                    :progress="item.progress"
                    :status="item.status"
                    :is-merged="item.isMerged"
                    :url="item.url"
                    :selected="isItemSelected(item.id)"
                    @select="handleSelectItem"
                />
            </div>
            <!-- 分页控件 -->
            <n-pagination
                v-if="downloadedStore.totalPages > 1"
                v-model:page="downloadedStore.pagination.currentPage"
                :page-count="downloadedStore.totalPages"
                @update:page="downloadedStore.setCurrentPage"
                style="position: absolute; bottom: 10px; right: 15px"
            />
        </div>
    </main-wrapper>
</template>

<style scoped lang="less">
.list-ctr {
    margin-top: 1rem;
    min-height: calc(100% - 1rem);
    border-radius: 5px;
    background-color: #fff;
    position: relative;

    .empty-ctr {
        position: absolute;
        top: 0;
        left: 0;
        right: 0;
        bottom: 0;
        display: flex;
        justify-content: center; /* 控制水平方向居中 */
        align-items: center; /* 控制垂直方向居中 */
    }

    .list-wrap {
        display: flex;
        flex-direction: column; /* 设置主轴为垂直方向 */
        align-items: center; /* 控制水平方向上的对齐 */
        width: 100%;
        .multi-choice-ctr {
            width: 95%;
            display: flex;
            justify-content: space-between;
            align-items: center;
            padding: 1rem 0;

            .opera-ctr {
                display: flex;
                flex-direction: row;
                gap: 10px;
            }
        }
    }
}
</style>
