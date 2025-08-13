use std::env;
use std::option::Option::None;
use std::rc::Rc;
use std::sync::Arc;

use clap::Parser;
use snix_eval::{EvalIO, EvalMode};
use snix_glue::snix_io::SnixIO;
use snix_glue::snix_store_io::SnixStoreIO;

fn parse_code(snix_store_io: Rc<SnixStoreIO>, code: &str) -> Option<snix_eval::Value> {
    // Wrap with SnixIO, so <nix/fetchurl.nix can be imported.
    let mut evaluation_builder = snix_eval::Evaluation::builder(Box::new(SnixIO::new(
        snix_store_io.clone() as Rc<dyn EvalIO>,
    )) as Box<dyn EvalIO>)
    .enable_import()
    .mode(EvalMode::Strict);

    evaluation_builder =
        snix_glue::builtins::add_derivation_builtins(evaluation_builder, Rc::clone(&snix_store_io));
    evaluation_builder =
        snix_glue::builtins::add_fetcher_builtins(evaluation_builder, Rc::clone(&snix_store_io));
    evaluation_builder =
        snix_glue::builtins::add_import_builtins(evaluation_builder, Rc::clone(&snix_store_io));
    evaluation_builder = snix_glue::configure_nix_path(evaluation_builder, &None);

    evaluation_builder.build().evaluate(code, None).value
}

fn build_derivation(snix_store_io: Rc<SnixStoreIO>, out_path: &std::path::Path) -> bool {
    // path_exists will build the output path when the store has a derivation that can build
    snix_store_io.path_exists(out_path).unwrap_or(false)
}

fn main() -> Result<(), ()> {
    let tokio_runtime = tokio::runtime::Runtime::new().expect("failed to setup tokio runtime");
    let args: Vec<String> = env::args().collect();
    assert!(args.len() > 2);
    let oci_path = &args[1];
    let fuse_mount_dir = &args[2];

    let (blob_service, directory_service, path_info_service, nar_calculation_service) =
        tokio_runtime
            .block_on(snix_store::utils::construct_services(
                snix_store::utils::ServiceUrlsMemory::parse_from(std::iter::empty::<&str>()),
            ))
            .unwrap();

    let build_service = tokio_runtime
        .block_on(snix_build::buildservice::from_addr(
            format!("oci://{}", oci_path).as_ref(),
            blob_service.clone(),
            directory_service.clone(),
        ))
        .expect("Expected buildservice");

    let snix_store_io = Rc::new(SnixStoreIO::new(
        blob_service.clone(),
        directory_service.clone(),
        path_info_service.clone(),
        nar_calculation_service.into(),
        Arc::from(build_service),
        tokio_runtime.handle().clone(),
        Vec::new(),
    ));

    let code = "let message = \"Hello world\";\
    in (derivation {   name = \"my-message\";\
        system = \"x86_64-linux\";\
        builder = \"/bin/sh\";\
        args = [\"-c\" \"echo '${message}' > $out\"]; }\
    ).outPath";

    if let Some(snix_eval::Value::String(nix_string)) = parse_code(snix_store_io.clone(), code) {
        let out_path =
            std::path::Path::new(nix_string.as_str().expect("Nix string is not convertible"));
        build_derivation(snix_store_io.clone(), out_path);
        let out_store_path =
            nix_compat::store_path::StorePath::from_absolute_path(nix_string.as_bytes())
                .expect("Could not build an absolute path from the out path");
        let known_paths = snix_store_io.known_paths.borrow();
        let derivation_path = known_paths
            .get_drv_path_for_output_path(&out_store_path)
            .expect("Derivation was not found");
        let drv = known_paths.get_drv_by_drvpath(&derivation_path);

        println!(
            "The out path of our derivation is: /nix/store/{}",
            out_store_path
        );
        println!("The derivation path is: /nix/store/{}", derivation_path);
        println!("The derivation is: {:?}", drv.expect("Derivation broken"));
    }

    let fuse_daemon = tokio_runtime
        .block_on(async move {
            let filesystem = snix_store::pathinfoservice::make_fs(
                blob_service,
                directory_service,
                path_info_service,
                true,
                true,
            );

            println!("Mounting the store to {}, CTRL-C to umount", fuse_mount_dir);
            snix_castore::fs::fuse::FuseDaemon::new(
                filesystem,
                std::path::PathBuf::from(fuse_mount_dir),
                2,
                true,
            )
        })
        .expect("Fuse daemon failed to start");

    tokio_runtime.spawn({
        let fuse_daemon = fuse_daemon.clone();
        async move {
            tokio::signal::ctrl_c().await.unwrap();
            tokio::task::spawn_blocking(move || fuse_daemon.unmount()).await??;
            Ok::<_, std::io::Error>(())
        }
    });

    fuse_daemon.wait();

    Ok(())
}
