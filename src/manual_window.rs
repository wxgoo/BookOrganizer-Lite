//! 「使用手册」窗口：tao 原生窗口 + wry WebView 渲染内嵌 HTML。
//!
//! 架构说明：tao 不允许同一进程安全地运行两个事件循环（主程序 eframe 已占一个），
//! 因此手册窗口以**独立子进程**方式运行——同一个 exe 加 `manual` 子命令，
//! 子进程在主线程跑 tao 事件循环，关闭窗口即子进程退出；主程序通过进程句柄感知关闭。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// 主程序侧：拉起手册子进程；`already_open` 防止重复弹窗，子进程退出后置回 false。
pub fn open_manual_window(exe: std::path::PathBuf, already_open: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        match std::process::Command::new(&exe).arg("manual").spawn() {
            Ok(mut child) => {
                let _ = child.wait();
            }
            Err(_) => {}
        }
        already_open.store(false, Ordering::Relaxed);
    });
}

/// 子进程侧：在主线程阻塞运行手册窗口，直到用户关闭（进程随之退出）。
pub fn run_manual_blocking(html: String) -> Result<(), String> {
    use tao::event::{Event, WindowEvent};
    use tao::event_loop::{ControlFlow, EventLoop};
    use tao::window::WindowBuilder;
    use wry::WebViewBuilder;

    let event_loop = EventLoop::new();
    let window = WindowBuilder::new()
        .with_title("书格 · 使用手册")
        .with_inner_size(tao::dpi::LogicalSize::new(1020.0, 880.0))
        .with_min_inner_size(tao::dpi::LogicalSize::new(720.0, 560.0))
        .build(&event_loop)
        .map_err(|e| format!("创建手册窗口失败：{e}"))?;

    let _webview = WebViewBuilder::new()
        .with_html(html)
        .build(&window)
        .map_err(|e| format!("创建 WebView 失败（需系统 WebView2 运行时）：{e}"))?;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        if let Event::WindowEvent { event: WindowEvent::CloseRequested, .. } = event {
            *control_flow = ControlFlow::Exit;
        }
    });
}
