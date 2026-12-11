use super::*;

const CELL: CellSize = CellSize {
    width: 10,
    height: 22,
};
const INK: Rgb = (56, 242, 176);

fn meters(renderer: &mut Renderer, value: f64, hide: bool) -> (Buffer, Vec<u8>) {
    let area = Rect::new(0, 0, 10, 2);
    let mut buf = Buffer::empty(area);
    for pos in area.positions() {
        buf[pos].set_symbol("─").set_bg(th().panel);
    }
    let mut plots = Plots::new(Some(CELL));
    plots.track(row(area, 0, 0, 10), value, th().accent, false);
    plots.track(row(area, 1, 0, 10), 0.75, th().brand, false);
    if hide {
        // Simulate a notification covering only one end of the top meter.
        plots.exclude(row(area, 0, 8, 2));
    }
    let mut bytes = Vec::new();
    renderer.finish(&mut buf, plots, &mut bytes);
    (buf, bytes)
}

#[test]
fn redraws_only_changed_plots_and_restores_every_retired_cell() {
    let count = |bytes: &[u8]| bytes.windows(2).filter(|w| *w == b"\x1bP").count();
    let mut renderer = Renderer::default();
    let (_, first) = meters(&mut renderer, 0.54, false);
    assert_eq!(count(&first), 2);
    let (stable, bytes) = meters(&mut renderer, 0.54, false);
    assert!(bytes.is_empty());
    assert!(stable
        .content
        .iter()
        .all(|c| c.diff_option == CellDiffOption::Skip));

    // Both values would occupy the same number of terminal columns.
    let (_, changed) = meters(&mut renderer, 0.53, false);
    assert_eq!(count(&changed), 1);
    let (hidden, bytes) = meters(&mut renderer, 0.53, true);
    assert!(bytes.is_empty());
    for x in 0..10 {
        assert_eq!(hidden[(x, 0)].diff_option, CellDiffOption::AlwaysUpdate);
        assert_eq!(hidden[(x, 1)].diff_option, CellDiffOption::Skip);
    }
    let (_, restored) = meters(&mut renderer, 0.53, false);
    assert_eq!(count(&restored), 1);
}

#[test]
fn a_new_viewport_or_cell_size_invalidates_even_stationary_graphics() {
    let mut renderer = Renderer::default();
    for (w, cell) in [
        (80, CELL),
        (100, CELL),
        (
            100,
            CellSize {
                width: 7,
                height: 17,
            },
        ),
    ] {
        let mut buf = Buffer::empty(Rect::new(0, 0, w, 24));
        let mut plots = Plots::new(Some(cell));
        let area = Rect::new(0, 0, 3, 1);
        plots.brand(area);
        buf[(0, 0)].set_bg(th().surface);
        let mut bytes = Vec::new();
        renderer.finish(&mut buf, plots, &mut bytes);
        assert!(!bytes.is_empty());
        assert_eq!(renderer.previous[0].pixels.width, 3 * cell.width);
    }
}

#[test]
fn missing_metrics_oversized_images_and_text_collisions_fall_back_to_cells() {
    let area = Rect::new(0, 0, 30, 8);
    let mut plots = Plots::default();
    assert_eq!(
        plots
            .meter(row(area, 0, 0, 30), 0.7, th().accent)
            .iter()
            .map(Span::width)
            .sum::<usize>(),
        30
    );
    assert!(plots.items.is_empty());
    let mut plots = Plots::new(Some(CELL));
    plots.brand(Rect::new(0, 0, 330, 40));
    plots.brand(Rect::new(0, 0, 40, 50));
    plots.brand(row(area, 8, 1, 2));
    assert!(plots.items.is_empty());

    let mut buf = Buffer::empty(area);
    buf[(0, 0)].set_bg(th().panel);
    buf[(7, 3)].set_symbol("x");
    plots.throughput(area, &[(1., 4.)], 0., 1., 4., INK);
    let mut renderer = Renderer::default();
    let mut bytes = Vec::new();
    renderer.finish(&mut buf, plots, &mut bytes);
    assert!(bytes.is_empty() && renderer.previous.is_empty());
    assert_eq!(buf[(7, 3)].symbol(), "x");
}

#[test]
fn bars_match_the_measured_columns_and_decreasing_samples_expose_the_background() {
    let bar = |value, outlier| super::super::GradientBarItem {
        value,
        outlier,
        label: "99".into(),
        badge: "42".into(),
    };
    let mut plots = Plots::new(Some(CELL));
    plots.bars(
        Rect::new(0, 0, 11, 5),
        &[bar(0, false), bar(10, false), bar(20, true)],
        20,
        None,
        INK,
    );
    let canvas = raster::draw(&plots.items[0]);
    let pixel = |x: usize, y: usize| canvas.palette[canvas.data[y * 110 + x] as usize];
    assert_eq!(pixel(20, 108), (0, 0, 0));
    assert_eq!(pixel(60, 54), (0, 0, 0));
    assert_eq!(pixel(60, 55), INK);
    assert_eq!(pixel(100, 0), (255, 214, 112));
    assert_eq!(pixel(86, 0), (0, 0, 0));
}

#[test]
fn throughput_keeps_the_peak_and_places_the_last_sample_at_the_endpoint() {
    let area = Rect::new(0, 0, 40, 7);
    let mut plots = Plots::new(Some(CELL));
    plots.throughput(
        area,
        &[(0., 0.), (3., 125.), (4., 10.), (6., 0.)],
        0.,
        6.,
        125.,
        INK,
    );
    let Kind::Wave { values, .. } = &plots.items[0].kind else {
        panic!("expected waveform")
    };
    assert_eq!(values.len(), 400);
    assert!(values.contains(&125.));
    assert_eq!(values.last(), Some(&0.));

    for (w, h) in [(1, 1), (1, 16), (2, 3), (50, 8)] {
        let area = Rect::new(0, 0, w, h);
        let mut plots = Plots::new(Some(CellSize {
            width: 6,
            height: 13,
        }));
        plots.throughput(area, &[(1., 0.)], 0., 1., 1., INK);
        let canvas = raster::draw(&plots.items[0]);
        assert_eq!(canvas.data.len(), area.area() as usize * 6 * 13);
        assert!(canvas
            .data
            .iter()
            .all(|&i| (i as usize) < canvas.palette.len()));
    }
}
