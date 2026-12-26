//! 长按整叠（bulk_take）：物品格上长按一下，把这一整叠一次拿到手上。
//!
//! 不拦截、不取消任何原有点击：短按还是原来的取一个/取一半；按住超过 400 毫秒才补动作。
//! - 容器/背包界面（`inventory`）：补一次原版「左键拿整叠」，走原版菜单点击。
//! - 创造模式物品栏（`creative`）：原版点一下只给一个，长按直接按原版创造模式发物品的
//!   规矩（`ServerboundSetCreativeModeSlot`）给一整叠，先填选中的格子。
//! 纯客户端，联机安全。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use mod_api::*;

/// 按住多少 tick 算长按（20 tick = 1 秒，这里 8 tick ≈ 400 毫秒）。
const HOLD_TICKS: u64 = 8;
/// 创造模式一次给多少：超过物品自己的堆叠上限会被主机截到上限。
const CREATIVE_COUNT: u32 = 64;

/// 一次按住：哪个界面、容器界面里的槽位下标（创造模式没有）、按下时的 tick。
struct Press {
    creative: bool,
    slot: Option<usize>,
    start: u64,
}

static PRESS: Mutex<Option<Press>> = Mutex::new(None);
static TICKS: AtomicU64 = AtomicU64::new(0);

fn lock() -> std::sync::MutexGuard<'static, Option<Press>> {
    PRESS.lock().unwrap_or_else(|e| e.into_inner())
}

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

/// 容器/背包界面：把这一格整叠拿到手上。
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
        let id = event.screen.id;
        if !matches!(event.button, 0 | 1) {
            return Flow::Continue;
        }
        let now = TICKS.load(Ordering::Relaxed);
        if id == "creative" {
            // 创造模式物品栏：指到哪个物品格就直接问主机，不用自己算格子坐标。
            if host.screen_hovered_item().is_none() {
                return Flow::Continue;
            }
            *lock() = Some(Press {
                creative: true,
                slot: None,
                start: now,
            });
            return Flow::Continue;
        }
        if id != "inventory" {
            return Flow::Continue;
        }
        let Some(menu) = local_menu(host) else { return Flow::Continue };
        let Some(boxes) = menu.slot_boxes(host) else { return Flow::Continue };
        let [mx, my] = event.screen.mouse;
        let Some(slot) = hit(&boxes, mx, my) else { return Flow::Continue };
        *lock() = Some(Press {
            creative: false,
            slot: Some(slot),
            start: now,
        });
        Flow::Continue
    }

    fn screen_mouse_button_released_pre(
        &self,
        _host: &dyn ClientHost,
        _event: &mut ScreenMouseButtonReleasedPreEvent<'_>,
    ) -> Flow {
        // 抬手就结束这次按住，短按什么都不做。
        *lock() = None;
        Flow::Continue
    }

    fn client_tick_post(&self, host: &mut dyn ClientHost, _event: &mut ClientTickPostEvent) {
        let now = TICKS.fetch_add(1, Ordering::Relaxed) + 1;
        let held = {
            let mut g = lock();
            match *g {
                Some(ref p) if now.wrapping_sub(p.start) < HOLD_TICKS => return,
                // 只触发一次，然后等抬手。
                _ => g.take(),
            }
        };
        let Some(p) = held else { return };
        if p.creative {
            // 界面可能已经关了：只在还开着创造物品栏、指针还在物品格上时给。
            let still_creative = host.observed_screen_id().is_some_and(|s| s.id == "creative");
            if !still_creative {
                return;
            }
            if let Some(key) = host.screen_hovered_item() {
                let _ = host.give(key, CREATIVE_COUNT);
            }
            return;
        }
        if let Some(slot) = p.slot {
            bulk_take(host, slot);
        }
    }
}
