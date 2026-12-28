#import <Cocoa/Cocoa.h>
#import <QuartzCore/QuartzCore.h>
#import <IOSurface/IOSurface.h>
#include <stdint.h>
#include <stdbool.h>
#include <string.h>

typedef void (*DroidVmTouchCallback)(bool down, int32_t x, int32_t y);
typedef void (*DroidVmKeyCallback)(uint16_t linux_keycode, bool pressed);
typedef void (*DroidVmCloseCallback)(void);
typedef void (*DroidVmResizeCallback)(int32_t w, int32_t h);

static DroidVmTouchCallback g_touch_cb = NULL;
static DroidVmKeyCallback g_key_cb = NULL;
static DroidVmCloseCallback g_close_cb = NULL;
static DroidVmResizeCallback g_resize_cb = NULL;
static id g_activity_token = nil;
static NSWindow *g_window = nil;
static NSView *g_view = nil;
static CALayer *g_display_layer = nil;
static IOSurfaceRef g_surfaces[2] = { NULL, NULL };
static int32_t g_surf_w = 0;
static int32_t g_surf_h = 0;
static int g_surf_idx = 0;

// Linux evdev keycodes (linux/input-event-codes.h)
static uint16_t mac_keycode_to_linux(uint16_t k) {
    switch (k) {
        case 0x00: return 30;  // A
        case 0x0B: return 48;  // B
        case 0x08: return 46;  // C
        case 0x02: return 32;  // D
        case 0x0E: return 18;  // E
        case 0x03: return 33;  // F
        case 0x05: return 34;  // G
        case 0x04: return 35;  // H
        case 0x22: return 23;  // I
        case 0x26: return 36;  // J
        case 0x28: return 37;  // K
        case 0x25: return 38;  // L
        case 0x2E: return 50;  // M
        case 0x2D: return 49;  // N
        case 0x1F: return 24;  // O
        case 0x23: return 25;  // P
        case 0x0C: return 16;  // Q
        case 0x0F: return 19;  // R
        case 0x01: return 31;  // S
        case 0x11: return 20;  // T
        case 0x20: return 22;  // U
        case 0x09: return 47;  // V
        case 0x0D: return 17;  // W
        case 0x07: return 45;  // X
        case 0x10: return 21;  // Y
        case 0x06: return 44;  // Z

        case 0x1D: return 11;  // 0
        case 0x12: return 2;   // 1
        case 0x13: return 3;   // 2
        case 0x14: return 4;   // 3
        case 0x15: return 5;   // 4
        case 0x17: return 6;   // 5
        case 0x16: return 7;   // 6
        case 0x1A: return 8;   // 7
        case 0x1C: return 9;   // 8
        case 0x19: return 10;  // 9

        case 0x24: return 28;  // Return -> KEY_ENTER
        case 0x30: return 15;  // Tab -> KEY_TAB
        case 0x31: return 57;  // Space -> KEY_SPACE
        case 0x33: return 14;  // Delete -> KEY_BACKSPACE
        case 0x35: return 158; // Escape -> KEY_BACK (Android Back!)
        case 0x1B: return 12;  // Minus
        case 0x18: return 13;  // Equal
        case 0x21: return 26;  // LeftBracket
        case 0x1E: return 27;  // RightBracket
        case 0x2A: return 43;  // Backslash
        case 0x29: return 39;  // Semicolon
        case 0x27: return 40;  // Quote
        case 0x32: return 41;  // Grave
        case 0x2B: return 51;  // Comma
        case 0x2F: return 52;  // Period
        case 0x2C: return 53;  // Slash

        case 0x7B: return 105; // Left -> KEY_LEFT
        case 0x7C: return 106; // Right -> KEY_RIGHT
        case 0x7D: return 108; // Down -> KEY_DOWN
        case 0x7E: return 103; // Up -> KEY_UP
        case 0x73: return 172; // Home -> KEY_HOMEPAGE
        case 0x75: return 111; // ForwardDelete -> KEY_DELETE
        default:   return 0;
    }
}

static void send_android_tap_key(uint16_t linux_keycode) {
    if (g_key_cb) {
        g_key_cb(linux_keycode, true);
        g_key_cb(linux_keycode, false);
    }
}

@interface DroidVmView : NSView
@property (nonatomic, assign) BOOL touching;
@end

@implementation DroidVmView

- (BOOL)acceptsFirstResponder {
    return YES;
}

- (BOOL)isFlipped {
    return NO;
}

// Intercept all pointer events above gfxstream's EmuGLViewWithMetal subview
- (NSView *)hitTest:(NSPoint)point {
    if (NSPointInRect(point, self.frame)) {
        return self;
    }
    return nil;
}

- (void)emitTouch:(BOOL)down event:(NSEvent *)event {
    if (!g_touch_cb) return;
    NSPoint p = [self convertPoint:event.locationInWindow fromView:nil];
    NSSize sz = self.bounds.size;
    if (sz.width <= 0 || sz.height <= 0) return;

    double nx = p.x / sz.width;
    double ny = 1.0 - (p.y / sz.height); // Flip macOS bottom-left -> Android top-left
    if (nx < 0.0) nx = 0.0;
    if (nx > 1.0) nx = 1.0;
    if (ny < 0.0) ny = 0.0;
    if (ny > 1.0) ny = 1.0;

    int32_t ax = (int32_t)(nx * 32767.0);
    int32_t ay = (int32_t)(ny * 32767.0);
    g_touch_cb(down, ax, ay);
}

- (void)mouseDown:(NSEvent *)event {
    [self.window makeFirstResponder:self];
    self.touching = YES;
    [self emitTouch:YES event:event];
}

- (void)mouseDragged:(NSEvent *)event {
    if (self.touching) {
        [self emitTouch:YES event:event];
    }
}

- (void)mouseUp:(NSEvent *)event {
    if (self.touching) {
        self.touching = NO;
        [self emitTouch:NO event:event];
    }
}

- (void)keyDown:(NSEvent *)event {
    NSEventModifierFlags mods = event.modifierFlags & NSEventModifierFlagDeviceIndependentFlagsMask;
    if (mods & NSEventModifierFlagCommand) {
        NSString *chars = [event.charactersIgnoringModifiers lowercaseString];
        if ([chars isEqualToString:@"h"]) {
            send_android_tap_key(172); // KEY_HOMEPAGE
            return;
        } else if ([chars isEqualToString:@"["]) {
            send_android_tap_key(158); // KEY_BACK
            return;
        } else if ([chars isEqualToString:@"r"]) {
            send_android_tap_key(580); // KEY_APPSELECT (Recents)
            return;
        } else if ([chars isEqualToString:@"p"]) {
            send_android_tap_key(116); // KEY_POWER
            return;
        } else if ([chars isEqualToString:@"q"]) {
            [self.window close];
            return;
        }
    }
    uint16_t code = mac_keycode_to_linux(event.keyCode);
    if (code != 0 && g_key_cb) {
        g_key_cb(code, true);
    }
}

- (void)keyUp:(NSEvent *)event {
    uint16_t code = mac_keycode_to_linux(event.keyCode);
    if (code != 0 && g_key_cb) {
        g_key_cb(code, false);
    }
}

- (void)flagsChanged:(NSEvent *)event {
    NSEventModifierFlags mods = event.modifierFlags;
    if (event.keyCode == 0x38 || event.keyCode == 0x3C) {
        bool down = (mods & NSEventModifierFlagShift) != 0;
        if (g_key_cb) g_key_cb(42, down); // KEY_LEFTSHIFT
    } else if (event.keyCode == 0x3B || event.keyCode == 0x3E) {
        bool down = (mods & NSEventModifierFlagControl) != 0;
        if (g_key_cb) g_key_cb(29, down); // KEY_LEFTCTRL
    } else if (event.keyCode == 0x3A || event.keyCode == 0x3D) {
        bool down = (mods & NSEventModifierFlagOption) != 0;
        if (g_key_cb) g_key_cb(56, down); // KEY_LEFTALT
    }
}

@end

@interface DroidVmWindowDelegate : NSObject <NSWindowDelegate, NSApplicationDelegate>
@end

@implementation DroidVmWindowDelegate

- (void)windowWillClose:(NSNotification *)notification {
    if (g_close_cb) {
        g_close_cb();
    }
    [NSApp stop:nil];
}

- (void)windowDidResize:(NSNotification *)notification {
    NSWindow *w = notification.object;
    if (w && w.contentView) {
        NSSize sz = w.contentView.bounds.size;
        if (g_display_layer) {
            [CATransaction begin];
            [CATransaction setDisableActions:YES];
            g_display_layer.frame = CGRectMake(0, 0, sz.width, sz.height);
            [CATransaction commit];
        }
        if (g_resize_cb) {
            g_resize_cb((int32_t)sz.width, (int32_t)sz.height);
        }
    }
}

- (BOOL)applicationShouldTerminateAfterLastWindowClosed:(NSApplication *)sender {
    return NO;
}

- (void)actionBack:(id)sender    { send_android_tap_key(158); }
- (void)actionHome:(id)sender    { send_android_tap_key(172); }
- (void)actionRecents:(id)sender { send_android_tap_key(580); }
- (void)actionPower:(id)sender   { send_android_tap_key(116); }
- (void)actionVolUp:(id)sender   { send_android_tap_key(115); }
- (void)actionVolDown:(id)sender { send_android_tap_key(114); }
- (void)actionQuit:(id)sender    { [g_window close]; }

@end

static DroidVmWindowDelegate *g_delegate = nil;

void *droidvm_window_create(
    int32_t win_w,
    int32_t win_h,
    const char *title_utf8,
    DroidVmTouchCallback touch_cb,
    DroidVmKeyCallback key_cb,
    DroidVmCloseCallback close_cb,
    DroidVmResizeCallback resize_cb
) {
    @autoreleasepool {
        g_touch_cb = touch_cb;
        g_key_cb = key_cb;
        g_close_cb = close_cb;
        g_resize_cb = resize_cb;

        // Permanently opt out of macOS App Nap so vCPUs & Metal never get timer-throttled!
        g_activity_token = [[NSProcessInfo processInfo]
            beginActivityWithOptions:(NSActivityUserInitiated | NSActivityLatencyCritical)
                              reason:@"droidvm Apple Silicon Android VMM"];

        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];

        g_delegate = [[DroidVmWindowDelegate alloc] init];
        [NSApp setDelegate:g_delegate];

        // Minimal macOS menu bar with Android navigation shortcuts
        NSMenu *menubar = [[NSMenu alloc] init];
        NSMenuItem *appItem = [[NSMenuItem alloc] init];
        [menubar addItem:appItem];
        NSMenu *appMenu = [[NSMenu alloc] initWithTitle:@"droidvm"];
        [appMenu addItemWithTitle:@"Quit droidvm" action:@selector(actionQuit:) keyEquivalent:@"q"];
        [appItem setSubmenu:appMenu];

        NSMenuItem *devItem = [[NSMenuItem alloc] init];
        [menubar addItem:devItem];
        NSMenu *devMenu = [[NSMenu alloc] initWithTitle:@"Device"];
        [devMenu addItemWithTitle:@"Back" action:@selector(actionBack:) keyEquivalent:@"["];
        [devMenu addItemWithTitle:@"Home" action:@selector(actionHome:) keyEquivalent:@"h"];
        [devMenu addItemWithTitle:@"Recents" action:@selector(actionRecents:) keyEquivalent:@"r"];
        [devMenu addItem:[NSMenuItem separatorItem]];
        [devMenu addItemWithTitle:@"Power" action:@selector(actionPower:) keyEquivalent:@"p"];
        [devMenu addItemWithTitle:@"Volume Up" action:@selector(actionVolUp:) keyEquivalent:@"+"];
        [devMenu addItemWithTitle:@"Volume Down" action:@selector(actionVolDown:) keyEquivalent:@"-"];
        [devItem setSubmenu:devMenu];
        [NSApp setMainMenu:menubar];

        NSRect rect = NSMakeRect(0, 0, win_w, win_h);
        NSWindowStyleMask style =
            NSWindowStyleMaskTitled |
            NSWindowStyleMaskClosable |
            NSWindowStyleMaskMiniaturizable |
            NSWindowStyleMaskResizable;

        g_window = [[NSWindow alloc] initWithContentRect:rect
                                               styleMask:style
                                                 backing:NSBackingStoreBuffered
                                                   defer:NO];
        NSString *title = title_utf8 ? [NSString stringWithUTF8String:title_utf8] : @"droidvm";
        [g_window setTitle:title];
        [g_window setContentAspectRatio:NSMakeSize(win_w, win_h)];
        [g_window setBackgroundColor:[NSColor blackColor]];
        [g_window setDelegate:g_delegate];
        [g_window center];

        DroidVmView *view = [[DroidVmView alloc] initWithFrame:rect];
        // Layer-HOSTING view (setLayer BEFORE setWantsLayer:YES!) so AppKit never
        // overwrites our Metal-backed IOSurface contents on redraw!
        CALayer *rootLayer = [CALayer layer];
        rootLayer.backgroundColor = CGColorGetConstantColor(kCGColorBlack);
        rootLayer.frame = CGRectMake(0, 0, win_w, win_h);

        g_display_layer = [CALayer layer];
        g_display_layer.frame = CGRectMake(0, 0, win_w, win_h);
        g_display_layer.contentsGravity = kCAGravityResizeAspect;
        g_display_layer.backgroundColor = CGColorGetConstantColor(kCGColorBlack);
        g_display_layer.opaque = YES;
        g_display_layer.autoresizingMask = kCALayerWidthSizable | kCALayerHeightSizable;
        [rootLayer addSublayer:g_display_layer];

        [view setLayer:rootLayer];
        [view setWantsLayer:YES];
        view.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
        g_view = view;

        [g_window setContentView:view];
        [g_window makeFirstResponder:view];
        [g_window makeKeyAndOrderFront:nil];
        [NSApp activateIgnoringOtherApps:YES];

        return (__bridge void *)g_window;
    }
}

static IOSurfaceRef create_bgra_iosurface(int32_t w, int32_t h) {
    size_t bpr = (((size_t)w * 4) + 63) & ~(size_t)63; // 64-byte Apple Silicon Metal alignment
    size_t alloc_size = bpr * (size_t)h;
    NSDictionary *props = @{
        (id)kIOSurfaceWidth: @(w),
        (id)kIOSurfaceHeight: @(h),
        (id)kIOSurfaceBytesPerElement: @(4),
        (id)kIOSurfaceBytesPerRow: @(bpr),
        (id)kIOSurfaceAllocSize: @(alloc_size),
        (id)kIOSurfacePixelFormat: @((uint32_t)'BGRA'),
    };
    return IOSurfaceCreate((__bridge CFDictionaryRef)props);
}

void droidvm_window_present_rgba(
    int32_t w,
    int32_t h,
    const uint8_t *rgba_pixels
) {
    if (!g_display_layer || !rgba_pixels || w <= 0 || h <= 0) return;

    if (w != g_surf_w || h != g_surf_h || !g_surfaces[0] || !g_surfaces[1]) {
        if (g_surfaces[0]) CFRelease(g_surfaces[0]);
        if (g_surfaces[1]) CFRelease(g_surfaces[1]);
        g_surfaces[0] = create_bgra_iosurface(w, h);
        g_surfaces[1] = create_bgra_iosurface(w, h);
        g_surf_w = w;
        g_surf_h = h;
    }

    int idx = g_surf_idx;
    g_surf_idx ^= 1;
    IOSurfaceRef surf = g_surfaces[idx];
    if (!surf) return;

    IOSurfaceLock(surf, 0, NULL);
    uint8_t *dst_base = (uint8_t *)IOSurfaceGetBaseAddress(surf);
    size_t dst_bpr = IOSurfaceGetBytesPerRow(surf);
    size_t src_bpr = (size_t)w * 4;
    if (dst_base) {
        // Swizzle RGBA8888 -> BGRA8888 (opaque alpha=255) into Metal-backed IOSurface
        for (int32_t row = 0; row < h; row++) {
            const uint8_t *s = rgba_pixels + (size_t)row * src_bpr;
            uint8_t *d = dst_base + (size_t)row * dst_bpr;
            for (int32_t x = 0; x < w; x++) {
                d[0] = s[2]; // B
                d[1] = s[1]; // G
                d[2] = s[0]; // R
                d[3] = 0xFF; // A
                s += 4;
                d += 4;
            }
        }
    }
    IOSurfaceUnlock(surf, 0, NULL);

    CFRetain(surf);
    dispatch_async(dispatch_get_main_queue(), ^{
        if (g_display_layer) {
            [CATransaction begin];
            [CATransaction setDisableActions:YES];
            g_display_layer.contents = (__bridge id)surf;
            [CATransaction commit];
        }
        CFRelease(surf);
    });
}

void droidvm_window_run_loop(void) {
    @autoreleasepool {
        [NSApp run];
    }
}

void droidvm_run_on_main_thread(void (*fn)(void *), void *ctx) {
    if ([NSThread isMainThread]) {
        fn(ctx);
    } else {
        dispatch_sync(dispatch_get_main_queue(), ^{
            fn(ctx);
        });
    }
}

void droidvm_window_stop(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        [NSApp stop:nil];
        // Post a synthetic event so [NSApp run] wakes up immediately
        NSEvent *ev = [NSEvent otherEventWithType:NSEventTypeApplicationDefined
                                         location:NSZeroPoint
                                    modifierFlags:0
                                        timestamp:0
                                     windowNumber:0
                                          context:nil
                                          subtype:0
                                            data1:0
                                            data2:0];
        [NSApp postEvent:ev atStart:YES];
    });
}
