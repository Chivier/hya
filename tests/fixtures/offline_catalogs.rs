/// Runs before `main` in the unit-test binary, so no test fetches the remote
/// model catalogs (models.dev, LiteLLM) by default. Child processes inherit it.
/// A test that needs a cached catalog removes the variable under its environment guard.
#[used]
#[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
#[cfg_attr(
    target_vendor = "apple",
    unsafe(link_section = "__DATA,__mod_init_func")
)]
static DISABLE_MODELS_FETCH: extern "C" fn() = {
    extern "C" fn init() {
        // SAFETY: no other thread exists before `main`.
        unsafe { std::env::set_var("HYA_DISABLE_MODELS_FETCH", "1") };
    }
    init
};
