import { invoke } from "@tauri-apps/api/core";

export const openFolder = async (folderPath) => {
    try {
        await invoke("open_folder", { path: folderPath });
        console.log("文件夹已打开:", folderPath);
    } catch (error) {
        console.error("无法打开文件夹:", error);
    }
};