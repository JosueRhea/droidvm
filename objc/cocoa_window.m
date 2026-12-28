#import <Cocoa/Cocoa.h>
#import <QuartzCore/QuartzCore.h>
#include <stdint.h>
#include <stdbool.h>
#include <string.h>

typedef void (*DroidVmTouchCallback)(bool down, int32_t x, int32_t y);
typedef void (*DroidVmKeyCallback)(uint16_t linux_keycode, bool pressed);
typedef void (*DroidVmCloseCallback)(void);
typedef void (*DroidVmResizeCallback)(int32_t w, int32_t h, float scale);

static DroidVmTouchCallback g_touch_cb = NULL;
static DroidVmKeyCallback g_key_cb = NULL;
static DroidVmCloseCallback g_close_cb = NULL;
static DroidVmResizeCallback g_resize_cb = NULL;
static id g_activity_token = nil;
static NSWindow *g_window = nil;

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

// Like Xcode's Simulator: a click on a background window also reaches the device.
- (BOOL)acceptsFirstMouse:(NSEvent *)event {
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

void droidvm_window_get_size(int32_t *w, int32_t *h, float *scale) {
    NSSize sz = g_window.contentView.bounds.size;
    *w = (int32_t)sz.width;
    *h = (int32_t)sz.height;
    *scale = (float)g_window.backingScaleFactor;
}

static void notify_resize(void) {
    if (!g_window || !g_resize_cb) return;
    int32_t w, h;
    float scale;
    droidvm_window_get_size(&w, &h, &scale);
    if (w > 0 && h > 0) g_resize_cb(w, h, scale);
}

@interface DroidVmWindowDelegate : NSObject <NSWindowDelegate, NSApplicationDelegate>
@end

@implementation DroidVmWindowDelegate

// The window stays up while Android shuts down; the process exits once the VM has stopped.
- (BOOL)windowShouldClose:(NSWindow *)sender {
    if (!g_close_cb) return YES;
    g_close_cb();
    return NO;
}

- (void)windowWillClose:(NSNotification *)notification {
    [NSApp stop:nil];
}

// Logging out or "Quit" from the Dock.
- (NSApplicationTerminateReply)applicationShouldTerminate:(NSApplication *)sender {
    if (!g_close_cb) return NSTerminateNow;
    g_close_cb();
    return NSTerminateLater;
}

- (void)windowDidResize:(NSNotification *)notification {
    notify_resize();
}

- (void)windowDidChangeBackingProperties:(NSNotification *)notification {
    notify_resize();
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
- (void)actionQuit:(id)sender    { [g_window performClose:nil]; }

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

        // Tall or tablet-sized devices start scaled down to fit the screen.
        NSSize room = NSScreen.mainScreen.visibleFrame.size;
        CGFloat fit = MIN(1.0, MIN(room.width * 0.95 / win_w, (room.height - 40) * 0.95 / win_h));
        NSRect rect = NSMakeRect(0, 0, round(win_w * fit), round(win_h * fit));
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
        [view setWantsLayer:YES];
        view.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;

        [g_window setContentView:view];
        [g_window makeFirstResponder:view];
        [g_window makeKeyAndOrderFront:nil];
        [NSApp activateIgnoringOtherApps:YES];

        return (__bridge void *)g_window;
    }
}

int32_t droidvm_max_fps(void) {
    return (int32_t)(g_window.screen ?: NSScreen.mainScreen).maximumFramesPerSecond;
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
