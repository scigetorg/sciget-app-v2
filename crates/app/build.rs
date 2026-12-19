fn main() {
    println!("cargo:rerun-if-changed=../../assets/icons/icon.ico");
    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("../../assets/icons/icon.ico");
        res.set("ProductName", "Sciget");
        res.set(
            "FileDescription",
            "Sciget Desktop — Native launcher for Sciget and Neurodesktop",
        );
        res.set("LegalCopyright", "Copyright (c) SciGet Contributors (BSD-3-Clause)");
        if let Err(err) = res.compile() {
            panic!("failed to compile Windows icon/version resource: {err}");
        }
    }
}
