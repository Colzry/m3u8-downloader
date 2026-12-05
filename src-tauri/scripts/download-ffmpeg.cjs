const fs = require("fs");
const path = require("path");
const https = require("https");

function getFFmpegDownloadInfo() {
    const targetTriple = (
        process.env.FFMPEG_TARGET ||
        process.env.TAURI_ENV_TARGET_TRIPLE ||
        ""
    ).trim();

    const baseUrl =
        "https://github.com/eugeneware/ffmpeg-static/releases/latest/download/";

    if (targetTriple) {
        if (targetTriple === "aarch64-apple-darwin") {
            return {
                url: baseUrl + "ffmpeg-darwin-arm64",
                fileName: "ffmpeg",
                targetKey: targetTriple,
            };
        }
        if (targetTriple === "x86_64-apple-darwin") {
            return {
                url: baseUrl + "ffmpeg-darwin-x64",
                fileName: "ffmpeg",
                targetKey: targetTriple,
            };
        }
        if (targetTriple.includes("windows")) {
            return {
                url: baseUrl + "ffmpeg-win32-x64",
                fileName: "ffmpeg.exe",
                targetKey: targetTriple,
            };
        }
        if (targetTriple.includes("linux")) {
            return {
                url: baseUrl + "ffmpeg-linux-x64",
                fileName: "ffmpeg",
                targetKey: targetTriple,
            };
        }
    }

    const platform = process.platform;
    const arch = process.arch;

    if (platform === "win32") {
        return {
            url: baseUrl + "ffmpeg-win32-x64",
            fileName: "ffmpeg.exe",
            targetKey: `${platform}-${arch}`,
        };
    } else if (platform === "darwin") {
        if (arch === "arm64") {
            return {
                url: baseUrl + "ffmpeg-darwin-arm64",
                fileName: "ffmpeg",
                targetKey: `${platform}-${arch}`,
            };
        } else {
            return {
                url: baseUrl + "ffmpeg-darwin-x64",
                fileName: "ffmpeg",
                targetKey: `${platform}-${arch}`,
            };
        }
    } else if (platform === "linux") {
        return {
            url: baseUrl + "ffmpeg-linux-x64",
            fileName: "ffmpeg",
            targetKey: `${platform}-${arch}`,
        };
    }

    throw new Error(`Unsupported platform: ${platform} ${arch}`);
}

function downloadFile(url, dest) {
    return new Promise((resolve, reject) => {
        const file = fs.createWriteStream(dest);

        https
            .get(url, (response) => {
                if (
                    response.statusCode === 302 ||
                    response.statusCode === 301
                ) {
                    file.close(() => {
                        downloadFile(response.headers.location, dest)
                            .then(resolve)
                            .catch(reject);
                    });
                    return;
                }

                if (response.statusCode !== 200) {
                    file.close(() => {
                        fs.unlink(dest, () => {});
                        reject(
                            new Error(
                                `HTTP ${response.statusCode}: ${response.statusMessage}`,
                            ),
                        );
                    });
                    return;
                }

                const totalSize = parseInt(
                    response.headers["content-length"],
                    10,
                );
                let downloaded = 0;
                let lastPercent = -1;

                response.on("data", (chunk) => {
                    downloaded += chunk.length;

                    if (totalSize) {
                        const percent = Math.floor(
                            (downloaded / totalSize) * 100,
                        );

                        if (percent !== lastPercent) {
                            lastPercent = percent;

                            const barLength = 20;
                            const filledLength = Math.floor(
                                (percent / 100) * barLength,
                            );
                            const bar =
                                "█".repeat(filledLength) +
                                "-".repeat(barLength - filledLength);

                            const downloadedMB = (
                                downloaded /
                                1024 /
                                1024
                            ).toFixed(2);
                            const totalMB = (totalSize / 1024 / 1024).toFixed(
                                2,
                            );

                            process.stdout.write(
                                `\r下载中: [${bar}] ${percent}% (${downloadedMB}MB / ${totalMB}MB)`,
                            );
                        }
                    }
                });

                response.pipe(file);

                file.on("finish", () => {
                    file.close(() => {
                        console.log("\n下载完成！");
                        resolve(dest);
                    });
                });
            })
            .on("error", (err) => {
                fs.unlink(dest, () => {});
                reject(err);
            });
    });
}

async function main() {
    const ffmpegDir = path.join(__dirname, "..", "bin");

    if (!fs.existsSync(ffmpegDir)) {
        fs.mkdirSync(ffmpegDir, { recursive: true });
    }

    const { url, fileName, targetKey } = getFFmpegDownloadInfo();
    console.log(`Downloading ffmpeg (${targetKey}) from: ${url}`);

    const finalPath = path.join(ffmpegDir, fileName);
    const markerPath = path.join(ffmpegDir, ".ffmpeg_target");

    const prevTarget = fs.existsSync(markerPath)
        ? fs.readFileSync(markerPath, "utf8").trim()
        : "";

    if (fs.existsSync(finalPath) && (!prevTarget || prevTarget === targetKey)) {
        if (!prevTarget) {
            fs.writeFileSync(markerPath, targetKey, "utf8");
        }
        console.log("FFmpeg already exists, skipping download");
        return;
    }

    try {
        await downloadFile(url, finalPath);
        if (process.platform !== "win32") {
            fs.chmodSync(finalPath, 0o755);
        }
        fs.writeFileSync(markerPath, targetKey, "utf8");
        console.log("FFmpeg download completed successfully");
    } catch (error) {
        console.error("Failed to download FFmpeg:", error.message);
        process.exit(1);
    }
}

main().catch(console.error);
