#[path = "../vendor/sayit/native/build.rs"]
mod runtime;

fn main() {
    runtime::stage_transcribe_runtime_libs();
    // Windows 程序清单不由 tauri-build 嵌，改由下面的 embed_windows_manifest 嵌给所有目标。
    let windows = tauri_build::WindowsAttributes::new_without_app_manifest();
    if let Err(error) = tauri_build::try_build(tauri_build::Attributes::new().windows_attributes(windows)) {
        panic!("tauri-build failed: {error:#}");
    }
    embed_windows_manifest();
}

/// 与 tauri-build 的默认清单（它的 windows-app-manifest.xml）内容相同。
const COMMON_CONTROLS_MANIFEST: &str = r#"<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency>
    <dependentAssembly>
      <assemblyIdentity
        type="win32"
        name="Microsoft.Windows.Common-Controls"
        version="6.0.0.0"
        processorArchitecture="*"
        publicKeyToken="6595b64144ccf1df"
        language="*"
      />
    </dependentAssembly>
  </dependency>
</assembly>
"#;

/// 给本包的**所有**可执行目标嵌入「依赖 Common-Controls 6.0」的程序清单。
///
/// 库的单元测试一旦链接到托盘 / 对话框代码，就会导入只有 comctl32 v6 才有的 `TaskDialogIndirect`；
/// v6 要靠程序清单声明依赖才会被加载。tauri-build 默认把清单和图标、版本信息编成同一份资源，却只
/// 挂给正式可执行文件（`cargo:rustc-link-arg-bins`），测试程序拿不到——那种测试程序一起不来就以
/// STATUS_ENTRYPOINT_NOT_FOUND 退出，一条测试都没跑。
///
/// cargo 没有只给测试程序挂资源的办法：`-tests` 指令挂不到库的默认测试目标上（给了测试名过滤词时
/// cargo 照样会构建它），对所有目标生效的指令又会让正式程序把 tauri-build 那份资源收到两次。
/// 所以让 tauri-build 不带清单，由这里把清单单独编一份、挂给所有目标：正式程序仍然只有一份清单。
fn embed_windows_manifest() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR is set by cargo"));
    std::fs::write(out.join("common-controls.manifest"), COMMON_CONTROLS_MANIFEST).expect("write the manifest");
    // 1 = CREATEPROCESS_MANIFEST_RESOURCE_ID，24 = RT_MANIFEST。
    std::fs::write(out.join("common-controls.rc"), "1 24 \"common-controls.manifest\"\n").expect("write the resource script");
    embed_resource::compile_for_everything(out.join("common-controls.rc"), embed_resource::NONE)
        .manifest_required()
        .expect("the Windows resource compiler must embed the app manifest: without it a test binary that links tray or dialog code cannot start");
}
