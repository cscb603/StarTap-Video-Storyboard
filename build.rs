// Windows 下把图标嵌入 exe 的 PE 资源，资源管理器/任务栏才能显示图标。
// 注意：embed_resource 需要 .rc 源文件；Windows RC 对中文路径支持差，统一用 ASCII 文件名。
fn main() {
    println!("cargo:rerun-if-changed=app_icon.rc");
    println!("cargo:rerun-if-changed=app_icon.ico");
    #[cfg(target_os = "windows")]
    embed_resource::compile("app_icon.rc", embed_resource::NONE);
}
