/// Runs before `main` in the unit-test binary, so no test fetches the remote
/// model catalogs (models.dev, LiteLLM) by default. Child processes inherit it.
/// An isolated pricing test can opt in to its own local catalog fixtures.
#[used]
#[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
#[cfg_attr(
    target_vendor = "apple",
    unsafe(link_section = "__DATA,__mod_init_func")
)]
static DISABLE_MODELS_FETCH: extern "C" fn() = {
    extern "C" fn init() {
        if std::env::var_os("HYA_TEST_PRIVATE_HOME_CASE").is_some()
            && std::env::var_os("HYA_TEST_CACHED_CATALOGS").is_some_and(|v| v == "1")
        {
            return;
        }
        // SAFETY: no other thread exists before `main`.
        unsafe { std::env::set_var("HYA_DISABLE_MODELS_FETCH", "1") };
    }
    init
};
