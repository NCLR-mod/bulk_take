//! 长按整叠（bulk_take）：容器/背包界面里长按一个物品格，把这一整叠拿到手上。
//!
//! 不拦截、不取消任何原有点击：短按还是原来的取一个/取一半；按住超过 400 毫秒，
//! 就补一次原版「左键拿整叠」把这一格整叠拿到手上（已经拿满就什么都不做）。
//! 纯客户端，只在本地菜单上发原版点击，联机安全。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use mod_api::*;

/// 按住多少 tick 算长按（20 tick = 1 秒，这里 8 tick ≈ 400 毫秒）。
const HOLD_TICKS: u64 = 8;

/// (槽位下标, 按下时的 tick)。None = 当前没有按住的格子。
static PRESS: Mutex<Option<(usize, u64)>> = Mutex::new(None);
static TICKS: AtomicU64 = AtomicU64::new(0);

/// 在槽位方框里找指针落点，返回菜单里的槽位下标。
fn hit(boxes: &[Option<[f32; 4]>], x: f32, y: f32) -> Option<usize> {
    boxes.iter().enumerate().find_map(|(i, b)| {
        let [bx, by, bw, bh] = (*b)?;
        (x >= bx && x < bx + bw && y >= by && y < by + bh).then_some(i)
    })
}

fn local_menu(host: &dyn ClientHost) -> Option<MenuRef> {
    host.local_player()?.container_menu(host)
}

/// 长按生效：把这一格整叠拿到手上。
fn bulk_take(host: &mut dyn ClientHost, slot: usize) {
    let Some(menu) = local_menu(host) else { return };
    // 槽里得真有东西（外层 None 表示槽位不存在或菜单失效）。
    let Some(Some(want)) = menu.slot(host, slot) else { return };
    if let Some(c) = menu.carried(host).flatten() {
        let same = want.same_item(&c);
        // 手上已经是同类的整叠了，不再动它。
        if same && c.count() >= want.count() {
            return;
        }
        // 手上有别的物品时不抢，免得把手上这叠换进箱子。
        if !same {
            return;
        }
    }
    let _ = menu.click(
        host,
        &[MenuClick::Pickup {
            slot: Some(slot),
            button: MouseButton::Left,
        }],
    );
}

#[derive(Default)]
struct BulkTakeMod;

#[mod_api::horizon_mod]
impl Hooks for BulkTakeMod {
    fn screen_mouse_button_pressed_pre(
        &self,
        host: &dyn ClientHost,
        event: &mut ScreenMouseButtonPressedPreEvent<'_>,
    ) -> Flow {
        // 只在容器/背包界面里认格子；别的界面一律不管。
        if event.screen.id != "inventory" {
            return Flow::Continue;
        }
        if !matches!(event.button, 0 | 1) {
            return Flow::Continue;
        }
        let Some(menu) = local_menu(host) else { return Flow::Continue };
        let Some(boxes) = menu.slot_boxes(host) else { return Flow::Continue };
        let [mx, my] = event.screen.mouse;
        let Some(slot) = hit(&boxes, mx, my) else { return Flow::Continue };
        let now = TICKS.load(Ordering::Relaxed);
        *PRESS.lock().unwrap_or_else(|e| e.into_inner()) = Some((slot, now));
        Flow::Continue
    }

    fn screen_mouse_button_released_pre(
        &self,
        _host: &dyn ClientHost,
        _event: &mut ScreenMouseButtonReleasedPreEvent<'_>,
    ) -> Flow {
        // 抬手就结束这次按住，短按什么都不做。
        *PRESS.lock().unwrap_or_else(|e| e.into_inner()) = None;
        Flow::Continue
    }

    fn client_tick_post(&self, host: &mut dyn ClientHost, _event: &mut ClientTickPostEvent) {
        let now = TICKS.fetch_add(1, Ordering::Relaxed) + 1;
        let pending = *PRESS.lock().unwrap_or_else(|e| e.into_inner());
        let Some((slot, start)) = pending else { return };
        if now.wrapping_sub(start) < HOLD_TICKS {
            return;
        }
        // 只触发一次，然后等抬手。
        *PRESS.lock().unwrap_or_else(|e| e.into_inner()) = None;
        bulk_take(host, slot);
    }
}
