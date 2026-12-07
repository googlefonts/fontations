use std::path::Path;

use criterion::{criterion_group, criterion_main, Criterion};
use read_fonts::{FontRef, TableProvider};
use write_fonts::{
    dump_table,
    from_obj::ToOwnedTable,
    tables::{gpos::Gpos, gsub::Gsub},
};

fn read_font(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../skera/test-data/fonts")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()))
}

fn bench_dump_layout_tables(c: &mut Criterion) {
    let fonts = [
        ("Amiri-Regular", "Amiri-Regular.ttf"),
        ("NotoNastaliqUrdu-Regular", "NotoNastaliqUrdu-Regular.ttf"),
        ("RobotoFlex-Variable", "RobotoFlex-Variable.ttf"),
        ("STIXTwoMath-Regular", "STIXTwoMath-Regular.ttf"),
        ("Fraunces", "Fraunces.ttf"),
    ];

    let mut group = c.benchmark_group("dump_table");
    for (label, file_name) in fonts {
        let bytes = read_font(file_name);
        let font = FontRef::new(&bytes).unwrap();

        if let Ok(gpos) = font.gpos() {
            let owned: Gpos = gpos.to_owned_table();
            // Sanity check once outside the loop.
            let _ = dump_table(&owned).expect("failed to dump GPOS");
            group.bench_function(format!("{label}/GPOS"), |b| {
                b.iter(|| dump_table(&owned).unwrap());
            });
        }

        if let Ok(gsub) = font.gsub() {
            let owned: Gsub = gsub.to_owned_table();
            let _ = dump_table(&owned).expect("failed to dump GSUB");
            group.bench_function(format!("{label}/GSUB"), |b| {
                b.iter(|| dump_table(&owned).unwrap());
            });
        }
    }
    group.finish();
}

criterion_group!(benches, bench_dump_layout_tables);
criterion_main!(benches);
