import { defineStore } from "pinia";
import { invoke } from "@tauri-apps/api/core";
import { useDownloadedStore } from "@/store/DownloadedStore.js";
import { useSettingStore } from "@/store/SettingStore.js";
import { listen } from "@tauri-apps/api/event";

export const useDownloadingStore = defineStore("Downloading", {
  /**
   status 0-已取消 1-等待中 2-下载中 3-下载完成 4-合并中 5-合并完成 10-初始化或新添加 400-合并失败 401-下载失败
   **/

  state: () => ({
    items: [], // 下载项列表（持久化）
    selectedItems: [], // 选中的下载项ID列表

    // 高频变化实时指标（不触发持久化，避免每秒全量写 localStorage）
    // { [id]: { progress, speed, isLive, message, details, startedAt, initialBytes } }
    liveStats: {},

    // 存储所有任务的监听器 { [taskId]: [listenFn1, listenFn2] }
    taskListeners: {},

    pagination: {
      currentPage: 1,
      pageSize: 5,
      total: 0,
    },
  }),

  getters: {
    paginatedItems: (state) => {
      const start =
        (state.pagination.currentPage - 1) * state.pagination.pageSize;
      const end = start + state.pagination.pageSize;
      return state.items.slice(start, end);
    },

    totalPages: (state) => {
      return Math.ceil(state.items.length / state.pagination.pageSize);
    },
  },

  actions: {
    // 强制合并：将所有已下载的分片合并为视频
    async forceMerge(id) {
      const item = this.getItemById(id);
      if (!item) return;

      const settingStore = useSettingStore();
      try {
        if (item.status === 2) {
          await invoke("cancel_download", { id });
        }

        const downloadedStore = useDownloadedStore();
        const unlisten = await listen("merge_video", (event) => {
          const data = event.payload;
          if (data.id === id && !data.isMerged) {
            this.updateItem(id, {
              status: 400,
              errorMessage: data.message || "合并失败",
            });
            unlisten();
            return;
          }
          if (data.id === id && data.isMerged) {
            if (settingStore.enableNotification) {
              const title = item?.title || "视频";
              invoke("send_notification_cmd", {
                title: "下载完成",
                body: `${title} 已下载完成`,
              }).catch((e) => console.error("发送通知失败:", e));
            }
            const found = this.items.find((i) => i.id === id);
            if (found) {
              Object.keys(data).forEach((key) => {
                found[key] = data[key];
              });
              downloadedStore.addItem(found);
              this.items = this.items.filter((i) => i.id !== id);
              delete this.liveStats[id];
              this.cleanupTaskListeners(id);
              this.adjustCurrentPageAfterRemove();
            }
            unlisten();
          }
        });

        this.updateItem(id, { status: 4 });

        await invoke("force_merge", {
          id,
          name: item.title,
          outputDir: item.downloadPath || settingStore.downloadPath,
          outputFormat: item.outputFormat || settingStore.outputFormat || "mp4",
          mergeConcurrency: settingStore.mergeCount || 2,
        });
      } catch (e) {
        console.error(`强制合并 ${id} 失败:`, e);
        this.updateItem(id, { status: 400, errorMessage: String(e) });
        throw e;
      }
    },

    // 停止直播录制并自动进入合并
    async stopLiveAndMerge(id) {
      try {
        await invoke("stop_live_download", { id });
      } catch (e) {
        console.error(`停止直播录制 ${id} 失败:`, e);
        throw e;
      }
    },

    // 在应用启动时调用，清理持久化加载的活跃状态
    init() {
      this.liveStats = {};
      for (const item of this.items) {
        if (
          item.status === 1 ||
          item.status === 2 ||
          item.status === 3 ||
          item.status === 4
        ) {
          item.status = item.progress > 0 ? 0 : 10;
        }
      }
    },

    setCurrentPage(page) {
      this.pagination.currentPage = Math.max(
        1,
        Math.min(page, this.totalPages || 1),
      );
    },

    setPageSize(size) {
      const nextSize = Math.max(1, size);
      if (this.pagination.pageSize === nextSize) return;
      this.pagination.pageSize = nextSize;
      this.pagination.currentPage = 1;
      this.updatePaginationTotal();
    },

    updatePaginationTotal() {
      this.pagination.total = this.items.length;
    },

    adjustCurrentPageAfterRemove() {
      this.updatePaginationTotal();
      if (this.paginatedItems.length === 0 && this.pagination.currentPage > 1) {
        this.setCurrentPage(this.pagination.currentPage - 1);
      }
    },

    addItem(item) {
      this.items.push(item);
      this.updatePaginationTotal();
    },

    // 通过 m3u8dl:// 深链添加并立即开始下载
    addDeepLinkDownload({ url, name }) {
      if (!url) return null;

      const settingStore = useSettingStore();
      const id = crypto.randomUUID();

      this.addItem({
        id,
        title: (name || "").trim() || "未命名视频",
        progress: 0,
        status: 10,
        url: url.trim(),
        downloadPath: settingStore.downloadPath,
        outputFormat: settingStore.outputFormat || "mp4",
        headers: {
          "User-Agent":
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36",
        },
      });

      this.startDownload(id);
      return id;
    },

    getItemById(id) {
      return this.items.find((item) => item.id === id) || null;
    },

    checkMaxDownloads(id) {
      const settingStore = useSettingStore();
      const activeCount = this.items.filter((item) => item.status === 2).length;

      if (activeCount >= settingStore.downloadCount) {
        this.updateItem(id, { status: 1 });
        return true;
      }
      return false;
    },

    // 取消下载（保留临时目录，支持断点续传）
    async cancelDownload(id) {
      const item = this.getItemById(id);
      if (!item) return;

      this.cleanupTaskListeners(id);

      if (item.status === 2) {
        try {
          await invoke("cancel_download", { id });
        } catch (e) {
          console.error(`取消任务 ${id} 失败:`, e);
        }
      }

      const lastProgress = this.liveStats[id]?.progress;
      const updates = { status: 0 };
      if (typeof lastProgress === "number" && lastProgress > 0) {
        updates.progress = lastProgress;
      }
      delete this.liveStats[id];
      this.updateItem(id, updates);

      await this.tryStartNextDownloads();
    },

    // 继续下载（使用断点续传；可传入 refreshOptions 更新过期 URL/Token）
    async continueDownload(id, refreshOptions = null) {
      if (refreshOptions?.url) {
        this.updateItem(id, {
          url: refreshOptions.url.trim(),
          selectedVideoUrl: null,
          selectedAudioUrl: null,
          selectedSubtitleUrl: null,
        });
      }
      const useRefresh = Boolean(refreshOptions?.refreshPlaylist);
      if (this.checkMaxDownloads(id)) {
        if (useRefresh) {
          this.updateItem(id, { pendingRefreshPlaylist: true });
        }
        return;
      }

      const item = this.getItemById(id);
      if (item) {
        await this.startDownload(id, useRefresh);
      }
    },

    // 移除下载项并删除临时目录
    async removeItem(id) {
      const item = this.getItemById(id);
      if (!item) return;
      const wasActive = item?.status === 2;

      try {
        const settingStore = useSettingStore();
        await invoke("delete_download", {
          id: id,
          outputDir: item.downloadPath || settingStore.downloadPath,
        });
      } catch (e) {
        console.error(`删除任务 ${id} 失败:`, e);
      }

      this.cleanupTaskListeners(id);
      delete this.liveStats[id];
      this.items = this.items.filter((i) => i.id !== id);
      this.selectedItems = this.selectedItems.filter((i) => i !== id);
      this.adjustCurrentPageAfterRemove();

      if (wasActive) {
        await this.tryStartNextDownloads();
      }
    },

    selectAll() {
      this.selectedItems = this.items.map((item) => item.id);
    },

    unselectAll() {
      this.selectedItems = [];
    },

    toggleItemSelection(id) {
      const index = this.selectedItems.indexOf(id);
      if (index === -1) {
        this.selectedItems.push(id);
      } else {
        this.selectedItems.splice(index, 1);
      }
    },

    updateItem(id, updates) {
      const item = this.items.find((item) => item.id === id);
      if (item) {
        Object.keys(updates).forEach((key) => {
          item[key] = updates[key];
        });
      }
    },

    clearSelectedItems() {
      this.selectedItems = [];
    },

    cleanupTaskListeners(taskId) {
      if (this.taskListeners[taskId]) {
        this.taskListeners[taskId].forEach((listen) => listen?.());
        delete this.taskListeners[taskId];
      }
    },

    // 启动新下载任务
    async startDownload(taskId, refreshPlaylist = false) {
      const settingStore = useSettingStore();
      const downloadedStore = useDownloadedStore();

      const currentItem = this.getItemById(taskId);
      if (!currentItem || currentItem.status === 2) {
        return;
      }

      const effectiveRefresh =
        refreshPlaylist || Boolean(currentItem.pendingRefreshPlaylist);

      if (this.checkMaxDownloads(taskId)) return;

      this.cleanupTaskListeners(taskId);

      this.liveStats[taskId] = {
        progress: currentItem.progress || 0,
        speed: "0.00 KB/s",
        isLive: false,
        details: null,
        startedAt: null,
        initialDownloaded: null,
      };
      this.updateItem(taskId, {
        status: 2,
        errorMessage: "",
        pendingRefreshPlaylist: false,
      });

      const [listenCreateDir, listenProgress, listenStartMerge, listenMerge] =
        await Promise.all([
          listen("create_temp_directory", (event) => {
            const data = event.payload;
            if (data.id === taskId && data.isCreatedTempDir) {
              const item = this.items.find((item) => item.id === taskId);
              if (item) {
                item.isCreatedTempDir = data.isCreatedTempDir;
              }
            }
          }),

          // 高频进度仅更新非持久化 liveStats，避免每秒写入 localStorage
          listen("download_progress", (event) => {
            const data = event.payload;
            if (data.id === taskId) {
              const item = this.getItemById(data.id);
              if (item && item.status === 2) {
                const prev = this.liveStats[taskId] || {};
                const downloadedNow = data.details?.downloaded ?? 0;
                const startedAt = prev.startedAt ?? Date.now();
                const initialDownloaded =
                  prev.initialDownloaded ?? downloadedNow;

                this.liveStats[taskId] = {
                  progress: data.progress,
                  speed: data.speed,
                  isLive: Boolean(data.isLive),
                  message: data.message,
                  details: data.details,
                  startedAt,
                  initialDownloaded,
                };
              }
            }
          }),

          listen("start_merge_video", (event) => {
            const data = event.payload;
            if (data.id === taskId) {
              const lastProgress = this.liveStats[taskId]?.progress ?? 100;
              this.updateItem(data.id, { status: 4, progress: lastProgress });
            }
            this.tryStartNextDownloads();
          }),

          listen("merge_video", (event) => {
            const data = event.payload;
            if (data.id === taskId && !data.isMerged) {
              const settingStore = useSettingStore();
              if (settingStore.enableNotification) {
                const item = this.items.find((i) => i.id === taskId);
                const title = item?.title || "视频";
                invoke("send_notification_cmd", {
                  title: "合并失败",
                  body: `${title} 合并失败`,
                }).catch((e) => {
                  console.error("发送通知失败:", e);
                });
              }
              this.updateItem(data.id, {
                status: 400,
                errorMessage: data.message || "合并失败",
              });
              delete this.liveStats[taskId];
              this.cleanupTaskListeners(taskId);
              this.tryStartNextDownloads();
              return;
            }
            if (data.id === taskId && data.isMerged) {
              const settingStore = useSettingStore();
              if (settingStore.enableNotification) {
                const item = this.items.find((i) => i.id === taskId);
                const title = item?.title || "视频";
                invoke("send_notification_cmd", {
                  title: "下载完成",
                  body: `${title} 已下载完成`,
                }).catch((e) => {
                  console.error("发送通知失败:", e);
                });
              }

              const item = this.items.find((i) => i.id === taskId);
              if (item) {
                Object.keys(data).forEach((key) => {
                  item[key] = data[key];
                });
                downloadedStore.addItem(item);
                this.items = this.items.filter((item) => item.id !== taskId);
                delete this.liveStats[taskId];
                this.cleanupTaskListeners(taskId);
                this.adjustCurrentPageAfterRemove();
              }
            }
          }),
        ]);

      this.taskListeners[taskId] = [
        listenCreateDir,
        listenProgress,
        listenStartMerge,
        listenMerge,
      ];

      const item = this.getItemById(taskId);
      if (item) {
        this.updateItem(item.id, { isDownloaded: true, status: 2, errorMessage: "" });
        await invoke("start_download", {
          id: item.id,
          url: item.url,
          name: item.title,
          outputDir: item.downloadPath || settingStore.downloadPath,
          threadCount: settingStore.threadCount,
          autoRetry: settingStore.autoRetryDownload,
          headers: item.headers || {},
          customKey: item.customKey || null,
          baseUrl: item.baseUrl || null,
          proxy: settingStore.proxyUrl || null,
          selectedVideoUrl: item.selectedVideoUrl || null,
          selectedAudioUrl: item.selectedAudioUrl || null,
          selectedSubtitleUrl: item.selectedSubtitleUrl || null,
          speedLimitKb: settingStore.speedLimitKb || 0,
          outputFormat: item.outputFormat || settingStore.outputFormat || "mp4",
          mergeConcurrency: settingStore.mergeCount || 2,
          refreshPlaylist: effectiveRefresh,
        }).catch(async (err) => {
          this.cleanupTaskListeners(taskId);
          const current = this.getItemById(taskId);
          if (!current) {
            delete this.liveStats[taskId];
            return;
          }

          const lastProgress = this.liveStats[taskId]?.progress;
          delete this.liveStats[taskId];

          const nextStatus = current.status === 400 ? 400 : 401;
          const updates = {
            status: nextStatus,
            errorMessage: String(err),
          };
          if (typeof lastProgress === "number" && lastProgress > 0) {
            updates.progress = lastProgress;
          }
          this.updateItem(taskId, updates);
          await this.tryStartNextDownloads();

          const title = current.title || "视频";
          if (settingStore.enableNotification) {
            invoke("send_notification_cmd", {
              title: nextStatus === 400 ? "合并失败" : "下载失败",
              body: `${title} ${nextStatus === 400 ? "合并失败" : "下载失败"}`,
            }).catch((e) => {
              console.error("发送通知失败:", e);
            });
          }
          this.$notify?.error({
            content: `${title}${nextStatus === 400 ? "合并失败" : "下载失败"}`,
            meta: String(err),
            keepAliveOnHover: true,
            duration: 5000,
          });
          console.error(`${title} 失败:`, err);
        });
      }
    },

    async tryStartNextDownloads() {
      const settingStore = useSettingStore();
      const activeCount = this.items.filter((item) => item.status === 2).length;
      const availableSlots = settingStore.downloadCount - activeCount;

      if (availableSlots <= 0) return;

      const waitingTasks = this.items
        .filter((item) => item.status === 1)
        .slice(0, availableSlots);

      for (const task of waitingTasks) {
        if (task.status === 1) {
          this.startDownload(task.id);
        }
      }
    },
  },
  // 仅持久化核心列表与分页配置，排除 liveStats / taskListeners
  persist: {
    pick: ["items", "pagination"],
  },
});
