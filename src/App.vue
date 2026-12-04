<script setup>
// 关闭编译后的应用非输入区右键菜单（允许在输入框/文本域内右键复制粘贴）
if (import.meta.env.PROD) {
    document.addEventListener("contextmenu", (e) => {
        const target = e.target;
        const isEditable =
            target instanceof HTMLElement &&
            (target.tagName === "INPUT" ||
                target.tagName === "TEXTAREA" ||
                target.isContentEditable);
        if (!isEditable) {
            e.preventDefault();
        }
    });
}
</script>

<template>
    <n-message-provider>
        <n-notification-provider>
            <n-modal-provider>
                <RouterView />
            </n-modal-provider>
        </n-notification-provider>
    </n-message-provider>
</template>
<style scoped></style>
