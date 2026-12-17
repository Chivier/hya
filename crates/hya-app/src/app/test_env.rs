use std::path::PathBuf;
#[path = "../../../../tests/fixtures/private_home.rs"]
pub(super) mod private_home;

pub(crate) fn isolated_home<F>(test: F) -> anyhow::Result<Option<PathBuf>> {
    run(test, false)
}

pub(crate) fn isolated_home_with_catalogs<F>(test: F) -> anyhow::Result<Option<PathBuf>> {
    run(test, true)
}

fn run<F>(test: F, cached_catalogs: bool) -> anyhow::Result<Option<PathBuf>> {
    private_home::run(test, |cmd, home| {
        cmd.env("HYA_PERMISSIONS_CONFIG", home.join("permissions.toml"));
        if cached_catalogs {
            cmd.env("HYA_TEST_CACHED_CATALOGS", "1")
                .env_remove("HYA_DISABLE_MODELS_FETCH");
        }
        Ok(())
    })
}
