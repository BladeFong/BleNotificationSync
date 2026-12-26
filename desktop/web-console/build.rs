//! 构建脚本：以 Windows 为目标时，把应用图标与版本信息嵌入可执行文件。
//! 资源脚本按包版本与包名生成到 OUT_DIR，再交给资源编译器；非 Windows 目标不做任何事。

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=icons/icon.ico");
    for name in [
        "CARGO_CFG_TARGET_OS",
        "CARGO_PKG_NAME",
        "CARGO_PKG_VERSION",
        "CARGO_PKG_VERSION_MAJOR",
        "CARGO_PKG_VERSION_MINOR",
        "CARGO_PKG_VERSION_PATCH",
    ] {
        println!("cargo:rerun-if-env-changed={name}");
    }

    // 资源只对 Windows 可执行文件有意义：其它目标既不生成脚本，也不调用资源编译器
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let package = env::var("CARGO_PKG_NAME").expect("缺少 CARGO_PKG_NAME");
    let version = env::var("CARGO_PKG_VERSION").expect("缺少 CARGO_PKG_VERSION");
    // Windows 版本信息的数值字段每段占 16 位。Cargo 版本只有三段数值，第四段固定为 0；
    // 预发布与构建元数据不是数值，只保留在版本字符串里
    let numeric = [
        env::var("CARGO_PKG_VERSION_MAJOR").expect("缺少 CARGO_PKG_VERSION_MAJOR"),
        env::var("CARGO_PKG_VERSION_MINOR").expect("缺少 CARGO_PKG_VERSION_MINOR"),
        env::var("CARGO_PKG_VERSION_PATCH").expect("缺少 CARGO_PKG_VERSION_PATCH"),
    ];
    let mut parts = [0u16; 3];
    for (part, value) in parts.iter_mut().zip(&numeric) {
        *part = value.parse().unwrap_or_else(|_| {
            panic!("包版本 {version} 的数值段 {value} 超出 Windows 版本信息可表示的范围（0~65535）")
        });
    }

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("缺少 OUT_DIR"));
    let script = out_dir.join("app.rc");
    fs::write(&script, resource_script(&package, &version, parts)).expect("写入资源脚本失败");

    // Windows 构建缺少资源编译器时直接失败：发布产物不能没有图标与版本信息
    embed_resource::compile(&script, embed_resource::NONE)
        .manifest_required()
        .unwrap();
}

/// 生成资源脚本：应用图标加版本信息。
/// 取值直接写进脚本而不经宏传入：资源编译器对带引号的宏值各有各的转义约定，经 shell 转发时引号还会丢
fn resource_script(package: &str, version: &str, numeric: [u16; 3]) -> String {
    // 图标写绝对路径：脚本在 OUT_DIR 里，相对路径不再指向 crate 根目录。
    // 统一用正斜杠：Windows 同样接受，且不必按资源脚本的字符串转义规则处理反斜杠
    let manifest_dir = env::var("CARGO_MANIFEST_DIR").expect("缺少 CARGO_MANIFEST_DIR");
    let icon = format!("{}/icons/icon.ico", manifest_dir.replace('\\', "/"));
    let [major, minor, patch] = numeric;

    let mut script = String::new();
    writeln!(script, "#pragma code_page(65001)").unwrap();
    // 应用图标：资源管理器选取数字标识最小的图标作为程序图标
    writeln!(script, "1 ICON \"{icon}\"").unwrap();
    write!(
        script,
        "1 VERSIONINFO
FILEVERSION     {major},{minor},{patch},0
PRODUCTVERSION  {major},{minor},{patch},0
FILEFLAGSMASK   0x3fL
FILEFLAGS       0x0L
FILEOS          0x40004L
FILETYPE        0x1L
FILESUBTYPE     0x0L
BEGIN
    BLOCK \"StringFileInfo\"
    BEGIN
        // 0409 = 英语（美国），04b0 = Unicode 代码页
        BLOCK \"040904b0\"
        BEGIN
            VALUE \"FileDescription\", \"BLE Notification Sync Web Console\"
            VALUE \"FileVersion\", \"{version}\"
            VALUE \"InternalName\", \"{package}\"
            VALUE \"OriginalFilename\", \"{package}.exe\"
            VALUE \"ProductName\", \"BLE Notification Sync\"
            VALUE \"ProductVersion\", \"{version}\"
        END
    END
    BLOCK \"VarFileInfo\"
    BEGIN
        // 与上面的字符串块对应：0x409 = 0409，1200 = 04b0
        VALUE \"Translation\", 0x409, 1200
    END
END
"
    )
    .unwrap();
    script
}
