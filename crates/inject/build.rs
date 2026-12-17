#[path = "../loader/winres.rs"] mod winres;

/// Runs without elevation, and tells Windows it knows Windows 10, so no
/// compatibility shims apply. Common Controls 6 has the task dialog that asks
/// which of several Discord installs to start.
const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
</assembly>
"#;

fn main() {
   println!("cargo:rustc-check-cfg=cfg(embedded_dll)");
   println!("cargo:rerun-if-env-changed=SUNBIRD_EMBED_DLL");
   if let Ok(path) = std::env::var("SUNBIRD_EMBED_DLL")
      && !path.is_empty()
      && std::path::Path::new(&path).is_file()
   {
      println!("cargo:rerun-if-changed={path}");
      println!("cargo:rustc-cfg=embedded_dll");
      println!("cargo:rustc-env=EMBEDDED_DLL_PATH={path}");
   }
   winres::embed(
      winres::Kind::App,
      "sunbird.exe",
      "Sunbird launcher for Discord Phoenix",
      Some(MANIFEST),
   );
}
