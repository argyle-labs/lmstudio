plugin_toolkit::instrument::bootstrap!();

fn main() -> plugin_toolkit::anyhow::Result<()> {
    plugin_toolkit::plugin::PluginServer::named(lmstudio::NAME, plugin_toolkit::plugin_version!())
        .service(lmstudio::Lmstudio)
        .model_backend(lmstudio::Lmstudio)
        .instance_config::<lmstudio::LmstudioInstance>()
        .serve()
}
