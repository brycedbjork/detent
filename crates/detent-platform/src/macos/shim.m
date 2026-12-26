#import <Cocoa/Cocoa.h>
#import <IOKit/IOKitLib.h>
#import <IOKit/hid/IOHIDManager.h>
#import <IOKit/hid/IOHIDLib.h>
#import <IOKit/hid/IOHIDUsageTables.h>
#import <IOKit/hidsystem/IOHIDEventSystemClient.h>
#import <IOKit/hidsystem/IOHIDServiceClient.h>
#import <CoreVideo/CoreVideo.h>
#import <ApplicationServices/ApplicationServices.h>
#import <pthread.h>
#import <signal.h>
#import <dlfcn.h>
#import <mach/mach_time.h>
#import <math.h>
#import <stdint.h>
#import <stdbool.h>
#import <string.h>

static const int64_t DETENT_MAGIC_TAG = 0x44544E54; // "DTNT"
static const int32_t LOGITECH_VID = 0x046D;
static const int32_t LOGITECH_HIDPP_PAGE = 0xFF00;

// Modifier bitmask matching Rust side
static const uint32_t MOD_CMD   = 1u << 0;
static const uint32_t MOD_CTRL  = 1u << 1;
static const uint32_t MOD_SHIFT = 1u << 2;
static const uint32_t MOD_ALT   = 1u << 3;

typedef struct {
    uint64_t registry_id;
    uint16_t vendor_id;
    uint16_t product_id;
    uint16_t usage_page;
    uint16_t usage;
    char product_name[128];
    char transport[32];
} DetentHidReceiverInfo;

typedef void (*DetentHidNotifyFn)(void *ctx, const uint8_t *report, size_t len);

typedef struct {
    bool (*on_wheel)(void *ctx, double dx, double dy, bool hi_res, uint32_t mods,
                     int32_t pid, const char *bundle_id, const char *proc_name,
                     double cx, double cy, uint64_t ts_ms, bool *needs_tick_out);
    bool (*on_middle_button)(void *ctx, bool pressed, int32_t pid,
                             const char *bundle_id, const char *proc_name,
                             double cx, double cy, uint64_t ts_ms, bool *needs_tick_out);
    bool (*on_pointer_move)(void *ctx, double dx, double dy, int32_t pid,
                            const char *bundle_id, const char *proc_name,
                            double cx, double cy, uint64_t ts_ms, bool *needs_tick_out);
    bool (*on_tick)(void *ctx, double dt_ms, uint64_t ts_ms);
    void (*on_tap_ready)(void *ctx);
    void (*on_wake)(void *ctx);
    bool (*on_tray_toggle_pause)(void *ctx);
    void (*on_tray_reload)(void *ctx);
    void (*on_tray_open_config)(void *ctx);
    void (*on_tray_quit)(void *ctx);
} DetentCallbacks;

static uint64_t detent_now_ms(void) {
    static mach_timebase_info_data_t tb = {0, 0};
    if (tb.denom == 0) {
        mach_timebase_info(&tb);
    }
    uint64_t t = mach_absolute_time();
    return (t * tb.numer) / (tb.denom * 1000000ULL);
}

static int64_t line_delta_from_px(double px) {
    if (fabs(px) < 0.01) return 0;
    double scaled = px / 10.0;
    double rounded = round(scaled);
    if (fabs(rounded) < 1.0) {
        return px > 0.0 ? 1 : -1;
    }
    return (int64_t)rounded;
}

// ============================================================================
// Permissions
// ============================================================================

bool detent_macos_ax_trusted(bool prompt) {
    if (!prompt) {
        return AXIsProcessTrusted();
    }
    NSDictionary *opts = @{(__bridge NSString *)kAXTrustedCheckOptionPrompt: @YES};
    return AXIsProcessTrustedWithOptions((__bridge CFDictionaryRef)opts);
}

int32_t detent_macos_hid_listen_access(void) {
    return CGPreflightListenEventAccess() ? 0 : 2;
}

// ============================================================================
// Logitech HID++ 2.0 IOHIDManager Transport
// ============================================================================

static int32_t hid_prop_int(IOHIDDeviceRef dev, CFStringRef key) {
    CFTypeRef val = IOHIDDeviceGetProperty(dev, key);
    if (val && CFGetTypeID(val) == CFNumberGetTypeID()) {
        int32_t out = 0;
        CFNumberGetValue((CFNumberRef)val, kCFNumberSInt32Type, &out);
        return out;
    }
    return 0;
}

static void hid_prop_str(IOHIDDeviceRef dev, CFStringRef key, char *dst, size_t cap) {
    dst[0] = '\0';
    CFTypeRef val = IOHIDDeviceGetProperty(dev, key);
    if (val && CFGetTypeID(val) == CFStringGetTypeID()) {
        CFStringGetCString((CFStringRef)val, dst, (CFIndex)cap, kCFStringEncodingUTF8);
    }
}

static size_t list_logitech_interfaces(DetentHidReceiverInfo *out, size_t max_count) {
    IOHIDManagerRef mgr = IOHIDManagerCreate(kCFAllocatorDefault, kIOHIDOptionsTypeNone);
    if (!mgr) return 0;

    // BLE combines ordinary mouse reports and HID++ long reports in one
    // interface. DeviceUsage matches secondary collections, unlike PrimaryUsage.
    NSArray *matches = @[
        @{@kIOHIDVendorIDKey: @(LOGITECH_VID),
          @kIOHIDPrimaryUsagePageKey: @(LOGITECH_HIDPP_PAGE)},
        @{@kIOHIDVendorIDKey: @(LOGITECH_VID),
          @kIOHIDPrimaryUsagePageKey: @(kHIDPage_GenericDesktop),
          @kIOHIDPrimaryUsageKey: @(kHIDUsage_GD_Mouse),
          @kIOHIDDeviceUsagePageKey: @0xFF43, @kIOHIDDeviceUsageKey: @0x0202},
    ];
    IOHIDManagerSetDeviceMatchingMultiple(mgr, (__bridge CFArrayRef)matches);
    // Enumerate without opening every device. Only open the selected registry ID.
    CFSetRef devices = IOHIDManagerCopyDevices(mgr);
    size_t count = 0;
    if (devices) {
        CFIndex n = CFSetGetCount(devices);
        if (n > 0) {
            IOHIDDeviceRef *arr = calloc((size_t)n, sizeof(IOHIDDeviceRef));
            CFSetGetValues(devices, (const void **)arr);
            for (CFIndex i = 0; i < n && count < max_count; i++) {
                IOHIDDeviceRef d = arr[i];
                int32_t max_out = hid_prop_int(d, CFSTR(kIOHIDMaxOutputReportSizeKey));
                if (max_out < 20 || hid_prop_int(d, CFSTR(kIOHIDMaxInputReportSizeKey)) < 20) continue;
                uint64_t rid;
                if (IORegistryEntryGetRegistryEntryID(IOHIDDeviceGetService(d), &rid) != KERN_SUCCESS) continue;
                DetentHidReceiverInfo *info = &out[count++];
                memset(info, 0, sizeof(*info));
                info->registry_id = rid;
                info->vendor_id = (uint16_t)hid_prop_int(d, CFSTR(kIOHIDVendorIDKey));
                info->product_id = (uint16_t)hid_prop_int(d, CFSTR(kIOHIDProductIDKey));
                info->usage_page = (uint16_t)hid_prop_int(d, CFSTR(kIOHIDPrimaryUsagePageKey));
                info->usage = (uint16_t)hid_prop_int(d, CFSTR(kIOHIDPrimaryUsageKey));
                hid_prop_str(d, CFSTR(kIOHIDProductKey), info->product_name, sizeof(info->product_name));
                hid_prop_str(d, CFSTR(kIOHIDTransportKey), info->transport, sizeof(info->transport));
            }
            free(arr);
        }
        CFRelease(devices);
    }

    CFRelease(mgr);
    return count;
}

size_t detent_macos_list_logitech_receivers(DetentHidReceiverInfo *out, size_t max_count) {
    @autoreleasepool {
        return list_logitech_interfaces(out, max_count);
    }
}

typedef struct {
    bool direct;
    IOHIDDeviceRef device;
    uint8_t input_buf[64];

    pthread_t thread;
    CFRunLoopRef runloop;
    pthread_mutex_t lock;
    pthread_cond_t cond;
    bool ready;
    bool closing;

    // Pending sync transaction filter
    bool waiting_reply;
    uint8_t expect_dev_idx;
    uint8_t expect_feat_idx;
    uint8_t expect_function;
    bool got_reply;
    uint8_t reply_buf[64];
    size_t reply_len;

    DetentHidNotifyFn notify_cb;
    void *notify_ctx;
} DetentHidHandle;

static void hid_input_report_cb(void *context, IOReturn result, void *sender,
                                IOHIDReportType type, uint32_t reportID,
                                uint8_t *report, CFIndex reportLength) {
    (void)sender; (void)type; (void)reportID;
    DetentHidHandle *h = (DetentHidHandle *)context;
    if (!h || result != kIOReturnSuccess || !report || reportLength < 7) return;
    if (report[0] != 0x10 && report[0] != 0x11) return;
    // Direct devices may respond as 0x00 to a request addressed to 0xff.
    if (h->direct && report[1] == 0) report[1] = 0xff;
    size_t len = (size_t)reportLength;
    if (len > 64) len = 64;

    bool matched_reply = false;
    DetentHidNotifyFn cb = NULL;
    void *cb_ctx = NULL;

    pthread_mutex_lock(&h->lock);
    if (h->waiting_reply && (report[0] == 0x10 || report[0] == 0x11)) {
        bool same_dev = (report[1] == h->expect_dev_idx);
        // Match the entire command (including software ID). A thumb event
        // on the same feature must never consume the configuration reply.
        bool same_command = report[2] == h->expect_feat_idx && report[3] == h->expect_function;
        bool is_err = (report[2] == 0xFF || report[2] == 0x8F)
                   && report[3] == h->expect_feat_idx && report[4] == h->expect_function;
        if (same_dev && (same_command || is_err)) {
            memcpy(h->reply_buf, report, len);
            h->reply_len = len;
            h->got_reply = true;
            h->waiting_reply = false;
            matched_reply = true;
            pthread_cond_broadcast(&h->cond);
        }
    }
    if (!matched_reply) {
        cb = h->notify_cb;
        cb_ctx = h->notify_ctx;
    }
    pthread_mutex_unlock(&h->lock);

    if (!matched_reply && cb) {
        cb(cb_ctx, report, len);
    }
}

static void hid_removed_cb(void *context, IOReturn result, void *sender) {
    (void)result; (void)sender;
    DetentHidHandle *h = context;
    pthread_mutex_lock(&h->lock);
    h->closing = true;
    pthread_cond_broadcast(&h->cond);
    pthread_mutex_unlock(&h->lock);
}

bool detent_macos_hid_removed(void *handle) {
    DetentHidHandle *h = handle;
    pthread_mutex_lock(&h->lock);
    bool removed = h->closing;
    pthread_mutex_unlock(&h->lock);
    return removed;
}

static void *hid_thread_main(void *arg) {
    DetentHidHandle *h = (DetentHidHandle *)arg;
    @autoreleasepool {
        CFRunLoopRef rl = CFRunLoopGetCurrent();

        pthread_mutex_lock(&h->lock);
        h->runloop = (CFRunLoopRef)CFRetain(rl);
        if (h->device) {
            IOHIDDeviceRegisterRemovalCallback(h->device, hid_removed_cb, h);
            IOHIDDeviceScheduleWithRunLoop(h->device, rl, kCFRunLoopDefaultMode);
            IOHIDDeviceRegisterInputReportCallback(
                h->device, h->input_buf, sizeof(h->input_buf), hid_input_report_cb, h);
        }
        h->ready = true;
        pthread_cond_broadcast(&h->cond);
        pthread_mutex_unlock(&h->lock);

        CFRunLoopRun();

        if (h->device) {
            IOHIDDeviceUnscheduleFromRunLoop(h->device, rl, kCFRunLoopDefaultMode);
        }
    }
    return NULL;
}

void *detent_macos_hid_open(uint64_t registry_id, bool direct) {
    io_service_t service = IOServiceGetMatchingService(kIOMainPortDefault,
                                                       IORegistryEntryIDMatching(registry_id));
    if (!service) return NULL;
    IOHIDDeviceRef chosen = IOHIDDeviceCreate(kCFAllocatorDefault, service);
    IOObjectRelease(service);
    if (!chosen) return NULL;
    IOReturn kr = IOHIDDeviceOpen(chosen, kIOHIDOptionsTypeNone);
    if (kr != kIOReturnSuccess) {
        fprintf(stderr, "[detent-hid] IOHIDDeviceOpen failed: 0x%x (check Input Monitoring)\n", kr);
        CFRelease(chosen);
        return NULL;
    }

    DetentHidHandle *h = calloc(1, sizeof(DetentHidHandle));
    h->direct = direct;
    h->device = chosen;
    pthread_mutex_init(&h->lock, NULL);
    pthread_cond_init(&h->cond, NULL);

    if (pthread_create(&h->thread, NULL, hid_thread_main, h) != 0) {
        IOHIDDeviceClose(chosen, kIOHIDOptionsTypeNone);
        CFRelease(chosen);
        pthread_mutex_destroy(&h->lock);
        pthread_cond_destroy(&h->cond);
        free(h);
        return NULL;
    }

    pthread_mutex_lock(&h->lock);
    while (!h->ready) {
        pthread_cond_wait(&h->cond, &h->lock);
    }
    pthread_mutex_unlock(&h->lock);
    return h;
}

void detent_macos_hid_set_notify(void *handle, DetentHidNotifyFn cb, void *ctx) {
    DetentHidHandle *h = (DetentHidHandle *)handle;
    if (!h) return;
    pthread_mutex_lock(&h->lock);
    h->notify_cb = cb;
    h->notify_ctx = ctx;
    pthread_mutex_unlock(&h->lock);
}

int32_t detent_macos_hid_send(void *handle, const uint8_t *report, size_t len) {
    DetentHidHandle *h = (DetentHidHandle *)handle;
    if (!h || !h->device || !report || len == 0) return -1;
    IOReturn kr = IOHIDDeviceSetReport(h->device, kIOHIDReportTypeOutput,
                                       (CFIndex)report[0], report, (CFIndex)len);
    return kr == kIOReturnSuccess ? 0 : (int32_t)kr;
}

int32_t detent_macos_hid_transact(void *handle, const uint8_t *tx, size_t tx_len,
                                  uint8_t *rx_out, size_t rx_cap, uint32_t timeout_ms) {
    DetentHidHandle *h = (DetentHidHandle *)handle;
    if (!h || !h->device || !tx || tx_len < 7 || !rx_out || rx_cap < 7) return -1;

    pthread_mutex_lock(&h->lock);
    if (h->closing) { pthread_mutex_unlock(&h->lock); return -2; }
    h->waiting_reply = true;
    h->got_reply = false;
    h->expect_dev_idx = tx[1];
    h->expect_feat_idx = tx[2];
    h->expect_function = tx[3];
    pthread_mutex_unlock(&h->lock);

    IOReturn kr = IOHIDDeviceSetReport(h->device, kIOHIDReportTypeOutput,
                                       (CFIndex)tx[0], tx, (CFIndex)tx_len);
    if (kr != kIOReturnSuccess) {
        pthread_mutex_lock(&h->lock);
        h->waiting_reply = false;
        pthread_mutex_unlock(&h->lock);
        return -2;
    }

    struct timespec ts;
    clock_gettime(CLOCK_REALTIME, &ts);
    uint64_t add_ns = (uint64_t)timeout_ms * 1000000ULL;
    ts.tv_sec += (time_t)(add_ns / 1000000000ULL);
    ts.tv_nsec += (long)(add_ns % 1000000000ULL);
    if (ts.tv_nsec >= 1000000000L) {
        ts.tv_sec += 1;
        ts.tv_nsec -= 1000000000L;
    }

    int32_t ret = -3; // timeout
    pthread_mutex_lock(&h->lock);
    while (!h->got_reply && !h->closing) {
        int wr = pthread_cond_timedwait(&h->cond, &h->lock, &ts);
        if (wr != 0) break;
    }
    if (h->got_reply) {
        size_t copy = h->reply_len < rx_cap ? h->reply_len : rx_cap;
        memcpy(rx_out, h->reply_buf, copy);
        ret = (int32_t)copy;
    }
    h->waiting_reply = false;
    pthread_mutex_unlock(&h->lock);
    return ret;
}

void detent_macos_hid_close(void *handle) {
    DetentHidHandle *h = (DetentHidHandle *)handle;
    if (!h) return;
    pthread_mutex_lock(&h->lock);
    h->closing = true;
    CFRunLoopRef rl = h->runloop;
    pthread_cond_broadcast(&h->cond);
    pthread_mutex_unlock(&h->lock);

    if (rl) {
        CFRunLoopStop(rl);
        CFRelease(rl);
    }
    pthread_join(h->thread, NULL);

    if (h->device) {
        IOHIDDeviceClose(h->device, kIOHIDOptionsTypeNone);
        CFRelease(h->device);
    }
    pthread_mutex_destroy(&h->lock);
    pthread_cond_destroy(&h->cond);
    free(h);
}

// ============================================================================
// Native macOS Event Injection
// ============================================================================

void detent_macos_emit_scroll(double dx, double dy, double cx, double cy, bool natural) {
    int64_t px_x = (int64_t)llround(dx);
    int64_t px_y = (int64_t)llround(dy);
    if (px_x == 0 && px_y == 0) return;

    CGEventRef ev = CGEventCreate(NULL);
    if (!ev) return;
    CGEventSetType(ev, kCGEventScrollWheel);
    CGEventSetLocation(ev, CGPointMake(cx, cy));
    CGEventSetFlags(ev, 0); // Prevent held Shift (speed boost) from turning vertical scroll horizontal
    CGEventSetIntegerValueField(ev, kCGEventSourceUserData, DETENT_MAGIC_TAG);
    CGEventSetIntegerValueField(ev, kCGScrollWheelEventIsContinuous, 1);
    CGEventSetIntegerValueField(ev, (CGEventField)137, natural ? 1 : 0);
    CGEventSetIntegerValueField(ev, kCGScrollWheelEventDeltaAxis1, line_delta_from_px(dy));
    CGEventSetIntegerValueField(ev, kCGScrollWheelEventPointDeltaAxis1, px_y);
    CGEventSetDoubleValueField(ev, kCGScrollWheelEventFixedPtDeltaAxis1, dy / 10.0);
    CGEventSetIntegerValueField(ev, kCGScrollWheelEventDeltaAxis2, line_delta_from_px(dx));
    CGEventSetIntegerValueField(ev, kCGScrollWheelEventPointDeltaAxis2, px_x);
    CGEventSetDoubleValueField(ev, kCGScrollWheelEventFixedPtDeltaAxis2, dx / 10.0);
    CGEventSetIntegerValueField(ev, kCGScrollWheelEventScrollPhase, 0);
    CGEventSetIntegerValueField(ev, kCGScrollWheelEventMomentumPhase, 0);
    CGEventPost(kCGSessionEventTap, ev);
    CFRelease(ev);
}

void detent_macos_emit_ctrl_wheel_zoom(double dy, double cx, double cy) {
    static double s_zoom_carry = 0.0;
    if (dy == 0.0) {
        s_zoom_carry = 0.0;
        return;
    }
    if (s_zoom_carry != 0.0 && ((s_zoom_carry > 0.0) != (dy > 0.0))) {
        s_zoom_carry = 0.0;
    }
    double total = s_zoom_carry + dy;
    int64_t px_y = (int64_t)llround(total);
    if (px_y == 0) {
        s_zoom_carry = total;
        return;
    }
    s_zoom_carry = total - (double)px_y;

    CGEventRef ev = CGEventCreate(NULL);
    if (!ev) return;
    CGEventSetType(ev, kCGEventScrollWheel);
    CGEventSetLocation(ev, CGPointMake(cx, cy));
    CGEventSetFlags(ev, kCGEventFlagMaskControl); // ctrlKey=true, Cmd/Shift/Alt stripped
    CGEventSetIntegerValueField(ev, kCGEventSourceUserData, DETENT_MAGIC_TAG);
    CGEventSetIntegerValueField(ev, kCGScrollWheelEventIsContinuous, 1);
    CGEventSetIntegerValueField(ev, (CGEventField)137, 1);
    CGEventSetIntegerValueField(ev, kCGScrollWheelEventDeltaAxis1, line_delta_from_px((double)px_y));
    CGEventSetIntegerValueField(ev, kCGScrollWheelEventPointDeltaAxis1, px_y);
    CGEventSetDoubleValueField(ev, kCGScrollWheelEventFixedPtDeltaAxis1, (double)px_y / 10.0);
    CGEventSetIntegerValueField(ev, kCGScrollWheelEventDeltaAxis2, 0);
    CGEventSetIntegerValueField(ev, kCGScrollWheelEventPointDeltaAxis2, 0);
    CGEventSetDoubleValueField(ev, kCGScrollWheelEventFixedPtDeltaAxis2, 0.0);
    CGEventSetIntegerValueField(ev, kCGScrollWheelEventScrollPhase, 0);
    CGEventSetIntegerValueField(ev, kCGScrollWheelEventMomentumPhase, 0);
    CGEventPost(kCGSessionEventTap, ev);
    CFRelease(ev);
}

void detent_macos_emit_swipe(double dx, int64_t phase, double cx, double cy) {
    int64_t px_x = (int64_t)llround(dx);
    CGPoint loc = CGPointMake(cx, cy);

    // 1. Continuous trackpad-phased ScrollWheel event
    CGEventRef scroll = CGEventCreate(NULL);
    if (scroll) {
        CGEventSetType(scroll, kCGEventScrollWheel);
        CGEventSetLocation(scroll, loc);
        CGEventSetFlags(scroll, 0);
        CGEventSetIntegerValueField(scroll, kCGEventSourceUserData, DETENT_MAGIC_TAG);
        CGEventSetIntegerValueField(scroll, kCGScrollWheelEventIsContinuous, 1);
        CGEventSetIntegerValueField(scroll, (CGEventField)137, 1);
        CGEventSetIntegerValueField(scroll, kCGScrollWheelEventDeltaAxis1, 0);
        CGEventSetIntegerValueField(scroll, kCGScrollWheelEventPointDeltaAxis1, 0);
        CGEventSetIntegerValueField(scroll, kCGScrollWheelEventDeltaAxis2, line_delta_from_px(dx));
        CGEventSetIntegerValueField(scroll, kCGScrollWheelEventPointDeltaAxis2, px_x);
        CGEventSetDoubleValueField(scroll, kCGScrollWheelEventFixedPtDeltaAxis2, dx / 10.0);
        CGEventSetIntegerValueField(scroll, kCGScrollWheelEventScrollPhase, phase);
        CGEventSetIntegerValueField(scroll, kCGScrollWheelEventMomentumPhase, 0);
        CGEventPost(kCGSessionEventTap, scroll);
        CFRelease(scroll);
    }

    // 2. Paired FluidTouchGesture (NSEventTypeGesture = 29, subtype 6 = horizontal swipe)
    CGEventRef gesture = CGEventCreate(NULL);
    if (gesture) {
        CGEventSetType(gesture, (CGEventType)29);
        CGEventSetLocation(gesture, loc);
        CGEventSetFlags(gesture, 0);
        CGEventSetIntegerValueField(gesture, kCGEventSourceUserData, DETENT_MAGIC_TAG);
        CGEventSetIntegerValueField(gesture, (CGEventField)110, 6);
        CGEventSetDoubleValueField(gesture, (CGEventField)118, dx);
        CGEventSetDoubleValueField(gesture, (CGEventField)119, 0.0);
        CGEventSetIntegerValueField(gesture, (CGEventField)132, phase);
        CGEventPost(kCGSessionEventTap, gesture);
        CFRelease(gesture);
    }
}

void detent_macos_emit_pinch(double magnification, int64_t phase, double cx, double cy) {
    CGEventRef ev = CGEventCreate(NULL);
    if (!ev) return;
    CGEventSetType(ev, (CGEventType)29); // NSEventTypeGesture -> NSEventTypeMagnify (30)
    CGEventSetLocation(ev, CGPointMake(cx, cy));
    CGEventSetFlags(ev, 0);
    CGEventSetIntegerValueField(ev, kCGEventSourceUserData, DETENT_MAGIC_TAG);
    CGEventSetIntegerValueField(ev, (CGEventField)110, 8); // kIOHIDEventTypeZoom / Magnify
    CGEventSetDoubleValueField(ev, (CGEventField)113, magnification);
    CGEventSetIntegerValueField(ev, (CGEventField)132, phase);
    CGEventPost(kCGSessionEventTap, ev);
    CFRelease(ev);
}

static uint64_t g_dock_swipe_seq = 0;

static void post_dock_swipe_pair(int32_t axis, double delta, double origin_offset,
                                 int64_t phase, bool natural) {
    CGEventRef e30 = CGEventCreate(NULL);
    CGEventRef e29 = CGEventCreate(NULL);
    if (!e30 || !e29) {
        if (e30) CFRelease(e30);
        if (e29) CFRelease(e29);
        return;
    }

    const double kDockSwipeMagic = 33231.0;
    const double weird_axis = (axis == 1) ? 1.401298464324817e-45 : 2.802596928649634e-45;

    CGEventSetFlags(e30, 0);
    CGEventSetIntegerValueField(e30, kCGEventSourceUserData, DETENT_MAGIC_TAG);
    CGEventSetDoubleValueField(e30, (CGEventField)55, 30.0);
    CGEventSetDoubleValueField(e30, (CGEventField)110, 23.0); // kIOHIDEventTypeDockSwipe
    CGEventSetDoubleValueField(e30, (CGEventField)132, (double)phase);
    CGEventSetDoubleValueField(e30, (CGEventField)134, (double)phase);
    CGEventSetDoubleValueField(e30, (CGEventField)124, origin_offset);
    Float32 ofs32 = (Float32)origin_offset;
    uint32_t ofs_bits = 0;
    memcpy(&ofs_bits, &ofs32, sizeof(ofs32));
    CGEventSetIntegerValueField(e30, (CGEventField)135, (int64_t)ofs_bits);
    CGEventSetDoubleValueField(e30, (CGEventField)41, kDockSwipeMagic);
    CGEventSetDoubleValueField(e30, (CGEventField)119, weird_axis);
    CGEventSetDoubleValueField(e30, (CGEventField)139, weird_axis);
    CGEventSetDoubleValueField(e30, (CGEventField)123, (double)axis);
    CGEventSetDoubleValueField(e30, (CGEventField)165, (double)axis);
    CGEventSetIntegerValueField(e30, (CGEventField)136, natural ? 1 : 0);

    if (phase == 4 || phase == 8) {
        double exit_speed = delta * 100.0;
        CGEventSetDoubleValueField(e30, (CGEventField)129, exit_speed);
        CGEventSetDoubleValueField(e30, (CGEventField)130, exit_speed);
    }

    CGEventSetFlags(e29, 0);
    CGEventSetIntegerValueField(e29, kCGEventSourceUserData, DETENT_MAGIC_TAG);
    CGEventSetDoubleValueField(e29, (CGEventField)55, 29.0);
    CGEventSetDoubleValueField(e29, (CGEventField)41, kDockSwipeMagic);

    CGEventPost(kCGSessionEventTap, e30);
    CGEventPost(kCGSessionEventTap, e29);
    CFRelease(e30);
    CFRelease(e29);
}

static void post_ctrl_arrow_key(CGKeyCode keycode) {
    CGEventRef down = CGEventCreateKeyboardEvent(NULL, keycode, true);
    CGEventRef up = CGEventCreateKeyboardEvent(NULL, keycode, false);
    if (down) {
        CGEventSetFlags(down, kCGEventFlagMaskControl);
        CGEventSetIntegerValueField(down, kCGEventSourceUserData, DETENT_MAGIC_TAG);
        CGEventPost(kCGSessionEventTap, down);
        CFRelease(down);
    }
    if (up) {
        CGEventSetFlags(up, kCGEventFlagMaskControl);
        CGEventSetIntegerValueField(up, kCGEventSourceUserData, DETENT_MAGIC_TAG);
        CGEventPost(kCGSessionEventTap, up);
        CFRelease(up);
    }
}

typedef void (*CoreDockSendNotificationFn)(CFStringRef notification, void *unknown);

void detent_macos_trigger_system_gesture(int32_t action) {
    // The physical button reports arrive on an IOKit thread. Dispatch the
    // built-in Mission Control application through AppKit on the main thread.
    if (action == 1) {
        dispatch_async(dispatch_get_main_queue(), ^{
            NSURL *url = [NSURL fileURLWithPath:@"/System/Applications/Mission Control.app"];
            [[NSWorkspace sharedWorkspace] openApplicationAtURL:url
                configuration:[NSWorkspaceOpenConfiguration configuration]
                completionHandler:^(NSRunningApplication *app, NSError *error) {
                    (void)app;
                    if (error) NSLog(@"[detent] Mission Control: %@", error);
                }];
        });
        return;
    }
    static CoreDockSendNotificationFn s_fn = NULL;
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{
        s_fn = (CoreDockSendNotificationFn)dlsym(RTLD_DEFAULT, "CoreDockSendNotification");
    });
    if (!s_fn) return;
    CFStringRef notif = NULL;
    if (action == 2) {
        notif = CFSTR("com.apple.expose.front.awake"); // App Expose
    } else if (action == 3) {
        notif = CFSTR("com.apple.showdesktop.awake");  // Show Desktop
    }
    if (notif) {
        s_fn(notif, NULL);
    }
}

void detent_macos_emit_dock_swipe(int32_t axis, double delta, double origin_offset,
                                  int64_t phase, bool natural) {
    // macOS 27+ ignores legacy CGEventField DockSwipe pairs; dispatch clean native CoreDock / Spaces actions.
    static BOOL s_is_macos27_plus = NO;
    static dispatch_once_t osOnce;
    dispatch_once(&osOnce, ^{
        NSOperatingSystemVersion v = [[NSProcessInfo processInfo] operatingSystemVersion];
        s_is_macos27_plus = (v.majorVersion >= 27);
    });

    if (s_is_macos27_plus) {
        static BOOL s_fired_for_gesture = NO;
        if (phase == 1) {
            s_fired_for_gesture = NO;
        }
        if (!s_fired_for_gesture && (fabs(origin_offset) >= 0.055 || phase == 4)) {
            if (phase == 8 || fabs(origin_offset) < 0.02) {
                s_fired_for_gesture = NO;
                return;
            }
            s_fired_for_gesture = YES;
            double dir = natural ? origin_offset : -origin_offset;
            if (axis == 2) {
                // Vertical: drag up (negative dy -> dir < 0) = Mission Control; drag down = App Expose
                detent_macos_trigger_system_gesture(dir < 0.0 ? 1 : 2);
            } else {
                // Horizontal: drag left (dir > 0) = next Space right (Ctrl+Right); drag right = Ctrl+Left
                post_ctrl_arrow_key(dir > 0.0 ? (CGKeyCode)124 : (CGKeyCode)123);
            }
        }
        if (phase == 4 || phase == 8) {
            s_fired_for_gesture = NO;
        }
        return;
    }

    if (phase == 1) {
        g_dock_swipe_seq += 1;
    }
    post_dock_swipe_pair(axis, delta, origin_offset, phase, natural);

    // Safety resend of Ended/Cancelled after 180ms if Dock missed the end frame under load
    if (phase == 4 || phase == 8) {
        uint64_t seq = g_dock_swipe_seq;
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(180 * NSEC_PER_MSEC)),
                       dispatch_get_main_queue(), ^{
            if (g_dock_swipe_seq == seq) {
                post_dock_swipe_pair(axis, delta, origin_offset, phase, natural);
            }
        });
    }
}

// ============================================================================
// Pointer speed & acceleration (per-device HID event system properties)
// ============================================================================
//
// macOS moves the cursor inside the HID event system before any CGEventTap
// sees a mouse-moved event, so rewriting tap deltas cannot change pointer
// speed. Instead, set the same per-service properties the Mouse tracking
// slider drives: HIDPointerResolution (16.16 DPI; lower = faster) for
// `pointer.speed`, and HIDMouseAcceleration (16.16; 0.6875 = macOS default)
// for `pointer.acceleration`. Originals are cached per service and restored
// when shaping is disabled or the daemon exits.

#define DETENT_PTR_MAX_SERVICES 32
#define DETENT_PTR_RES_KEY CFSTR("HIDPointerResolution")
#define DETENT_PTR_ACCEL_KEY CFSTR("HIDMouseAcceleration")

typedef struct {
    uint64_t registry_id;
    bool has_res;
    int64_t orig_res;
    bool has_accel;
    int64_t orig_accel;
} DetentPointerOriginal;

static pthread_mutex_t g_ptr_lock = PTHREAD_MUTEX_INITIALIZER;
static bool g_ptr_enabled = false;
static double g_ptr_speed = 1.0;
static double g_ptr_accel = 0.6875;
static DetentPointerOriginal g_ptr_orig[DETENT_PTR_MAX_SERVICES];
static size_t g_ptr_orig_len = 0;

static bool ptr_copy_i64(IOHIDServiceClientRef svc, CFStringRef key, int64_t *out) {
    CFTypeRef v = IOHIDServiceClientCopyProperty(svc, key);
    if (!v) return false;
    bool ok = CFGetTypeID(v) == CFNumberGetTypeID()
           && CFNumberGetValue((CFNumberRef)v, kCFNumberSInt64Type, out);
    CFRelease(v);
    return ok;
}

static void ptr_set_i64(IOHIDServiceClientRef svc, CFStringRef key, int64_t value) {
    CFNumberRef n = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt64Type, &value);
    if (!n) return;
    IOHIDServiceClientSetProperty(svc, key, n);
    CFRelease(n);
}

static uint64_t ptr_registry_id(IOHIDServiceClientRef svc) {
    uint64_t rid = 0;
    CFTypeRef v = IOHIDServiceClientGetRegistryID(svc);
    if (v && CFGetTypeID(v) == CFNumberGetTypeID()) {
        CFNumberGetValue((CFNumberRef)v, kCFNumberSInt64Type, &rid);
    }
    return rid;
}

static bool ptr_is_external_mouse(IOHIDServiceClientRef svc) {
    if (!IOHIDServiceClientConformsTo(svc, kHIDPage_GenericDesktop, kHIDUsage_GD_Mouse)) {
        return false;
    }
    // Leave built-in trackpads alone: they follow their own Trackpad settings.
    CFTypeRef builtin = IOHIDServiceClientCopyProperty(svc, CFSTR(kIOHIDBuiltInKey));
    bool is_builtin = builtin && CFGetTypeID(builtin) == CFBooleanGetTypeID()
                   && CFBooleanGetValue((CFBooleanRef)builtin);
    if (builtin) CFRelease(builtin);
    return !is_builtin;
}

static DetentPointerOriginal *ptr_find_orig(uint64_t rid) {
    for (size_t i = 0; i < g_ptr_orig_len; i++) {
        if (g_ptr_orig[i].registry_id == rid) return &g_ptr_orig[i];
    }
    return NULL;
}

// Caller holds g_ptr_lock. Returns how many pointing services were updated.
static int32_t ptr_apply_locked(void) {
    IOHIDEventSystemClientRef client = IOHIDEventSystemClientCreateSimpleClient(kCFAllocatorDefault);
    if (!client) return -1;
    CFArrayRef services = IOHIDEventSystemClientCopyServices(client);
    int32_t touched = 0;
    if (services) {
        CFIndex n = CFArrayGetCount(services);
        for (CFIndex i = 0; i < n; i++) {
            IOHIDServiceClientRef svc = (IOHIDServiceClientRef)CFArrayGetValueAtIndex(services, i);
            if (!svc || !ptr_is_external_mouse(svc)) continue;
            uint64_t rid = ptr_registry_id(svc);
            DetentPointerOriginal *orig = ptr_find_orig(rid);

            if (g_ptr_enabled) {
                if (!orig) {
                    if (g_ptr_orig_len >= DETENT_PTR_MAX_SERVICES) continue;
                    orig = &g_ptr_orig[g_ptr_orig_len++];
                    memset(orig, 0, sizeof(*orig));
                    orig->registry_id = rid;
                    orig->has_res = ptr_copy_i64(svc, DETENT_PTR_RES_KEY, &orig->orig_res);
                    orig->has_accel = ptr_copy_i64(svc, DETENT_PTR_ACCEL_KEY, &orig->orig_accel);
                }
                int64_t base_res = (orig->has_res && orig->orig_res > 0) ? orig->orig_res
                                                                          : ((int64_t)400 << 16);
                double speed = g_ptr_speed > 0.05 ? g_ptr_speed : 0.05;
                int64_t res = (int64_t)llround((double)base_res / speed);
                if (res < ((int64_t)1 << 16)) res = (int64_t)1 << 16;
                int64_t accel = (int64_t)llround(g_ptr_accel * 65536.0);
                if (accel < 0) accel = 0;
                ptr_set_i64(svc, DETENT_PTR_RES_KEY, res);
                ptr_set_i64(svc, DETENT_PTR_ACCEL_KEY, accel);
                touched++;
            } else if (orig) {
                if (orig->has_res) ptr_set_i64(svc, DETENT_PTR_RES_KEY, orig->orig_res);
                if (orig->has_accel) ptr_set_i64(svc, DETENT_PTR_ACCEL_KEY, orig->orig_accel);
                touched++;
            }
        }
        CFRelease(services);
    }
    if (!g_ptr_enabled) g_ptr_orig_len = 0;
    CFRelease(client);
    return touched;
}

int32_t detent_macos_apply_pointer(bool enabled, double speed, double acceleration) {
    pthread_mutex_lock(&g_ptr_lock);
    bool was_enabled = g_ptr_enabled;
    g_ptr_enabled = enabled;
    g_ptr_speed = speed;
    g_ptr_accel = acceleration;
    int32_t touched = (enabled || was_enabled) ? ptr_apply_locked() : 0;
    pthread_mutex_unlock(&g_ptr_lock);
    return touched;
}

// Re-apply the last requested pointer settings (new mouse plugged in, wake).
static void ptr_reapply(void) {
    pthread_mutex_lock(&g_ptr_lock);
    if (g_ptr_enabled) ptr_apply_locked();
    pthread_mutex_unlock(&g_ptr_lock);
}

static void ptr_mouse_matched_cb(void *context, IOReturn result, void *sender, IOHIDDeviceRef device) {
    (void)context; (void)result; (void)sender; (void)device;
    // The event-system service for a new device appears shortly after the IOHIDDevice.
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(400 * NSEC_PER_MSEC)),
                   dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{
        ptr_reapply();
    });
}

// ============================================================================
// Daemon Controller (CGEventTap + CVDisplayLink + NSWorkspace + Minimal Tray)
// ============================================================================

@interface DetentAppController : NSObject {
@public
    DetentCallbacks _cbs;
    void *_ctx;
    CFMachPortRef _tap;
    CFRunLoopSourceRef _tapSource;
    CVDisplayLinkRef _displayLink;
    uint64_t _lastTickMs;
    IOHIDManagerRef _mouseWatcher;
    BOOL _middleDragging;
    BOOL _gestureHeld;
    BOOL _showTray;
    BOOL _paused;
    NSStatusItem *_statusItem;
    NSMenuItem *_deviceMenuItem;
    NSMenuItem *_appMenuItem;
    NSMenuItem *_pauseMenuItem;
    NSTimer *_trustTimer;
}
- (void)startWithPrompt:(BOOL)prompt;
- (void)ensureDisplayLinkRunning;
- (void)stopDisplayLink;
- (void)updateTrayDevice:(NSString *)devLine app:(NSString *)appLine paused:(BOOL)paused;
- (void)shutdown;
@end

static DetentAppController *g_controller = nil;

static uint32_t mods_from_flags(CGEventFlags flags) {
    uint32_t m = 0;
    if (flags & kCGEventFlagMaskCommand)   m |= MOD_CMD;
    if (flags & kCGEventFlagMaskControl)   m |= MOD_CTRL;
    if (flags & kCGEventFlagMaskShift)     m |= MOD_SHIFT;
    if (flags & kCGEventFlagMaskAlternate) m |= MOD_ALT;
    return m;
}

void detent_macos_current_cursor_and_app(double *cx_out, double *cy_out, int32_t *pid_out,
                                         char *bundle_buf, size_t bundle_cap,
                                         char *name_buf, size_t name_cap) {
    CGPoint loc = CGPointZero;
    CGEventRef probe = CGEventCreate(NULL);
    if (probe) {
        loc = CGEventGetLocation(probe);
        CFRelease(probe);
    }
    if (cx_out) *cx_out = loc.x;
    if (cy_out) *cy_out = loc.y;

    bundle_buf[0] = '\0';
    name_buf[0] = '\0';
    pid_t pid = 0;

    // Resolve top-most visible window under cursor so scroll-under-cursor works even on background windows
    CFArrayRef wins = CGWindowListCopyWindowInfo(
        kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
        kCGNullWindowID
    );
    if (wins) {
        CFIndex count = CFArrayGetCount(wins);
        for (CFIndex i = 0; i < count; i++) {
            NSDictionary *info = (__bridge NSDictionary *)CFArrayGetValueAtIndex(wins, i);
            NSNumber *layer = info[(id)kCGWindowLayer];
            if (layer && layer.intValue != 0) continue;
            CGRect bounds = CGRectZero;
            if (CGRectMakeWithDictionaryRepresentation((__bridge CFDictionaryRef)info[(id)kCGWindowBounds], &bounds)) {
                if (CGRectContainsPoint(bounds, loc)) {
                    NSNumber *ownerPid = info[(id)kCGWindowOwnerPID];
                    if (ownerPid && ownerPid.intValue > 0) {
                        pid = (pid_t)ownerPid.intValue;
                        break;
                    }
                }
            }
        }
        CFRelease(wins);
    }

    NSRunningApplication *app = (pid > 0)
        ? [NSRunningApplication runningApplicationWithProcessIdentifier:pid]
        : [[NSWorkspace sharedWorkspace] frontmostApplication];
    if (app) {
        pid = app.processIdentifier;
        if (app.bundleIdentifier) strlcpy(bundle_buf, app.bundleIdentifier.UTF8String, bundle_cap);
        if (app.localizedName)    strlcpy(name_buf, app.localizedName.UTF8String, name_cap);
    }
    if (pid_out) *pid_out = (int32_t)pid;
}

static void resolve_app_for_event(CGEventRef event, int32_t *pid_out,
                                  char *bundle_buf, size_t bundle_cap,
                                  char *name_buf, size_t name_cap) {
    bundle_buf[0] = '\0';
    name_buf[0] = '\0';
    pid_t pid = (pid_t)CGEventGetIntegerValueField(event, kCGEventTargetUnixProcessID);
    NSRunningApplication *app = nil;
    if (pid > 0) {
        app = [NSRunningApplication runningApplicationWithProcessIdentifier:pid];
    }
    if (!app) {
        app = [[NSWorkspace sharedWorkspace] frontmostApplication];
        if (app) pid = app.processIdentifier;
    }
    *pid_out = (int32_t)pid;
    if (app.bundleIdentifier) {
        strlcpy(bundle_buf, app.bundleIdentifier.UTF8String, bundle_cap);
    }
    if (app.localizedName) {
        strlcpy(name_buf, app.localizedName.UTF8String, name_cap);
    }
}

static CVReturn display_link_cb(CVDisplayLinkRef dl, const CVTimeStamp *inNow,
                                const CVTimeStamp *inOutputTime, CVOptionFlags flagsIn,
                                CVOptionFlags *flagsOut, void *ctx) {
    (void)dl; (void)inNow; (void)inOutputTime; (void)flagsIn; (void)flagsOut;
    DetentAppController *ctrl = (__bridge DetentAppController *)ctx;
    if (!ctrl || !ctrl->_cbs.on_tick) return kCVReturnSuccess;

    uint64_t now = detent_now_ms();
    double dt = 8.33;
    if (ctrl->_lastTickMs > 0 && now > ctrl->_lastTickMs) {
        dt = (double)(now - ctrl->_lastTickMs);
        if (dt > 50.0) dt = 50.0;
    }
    ctrl->_lastTickMs = now;

    bool keep = ctrl->_cbs.on_tick(ctrl->_ctx, dt, now);
    if (!keep) {
        dispatch_async(dispatch_get_main_queue(), ^{
            [ctrl stopDisplayLink];
        });
    }
    return kCVReturnSuccess;
}

static CGEventRef detent_tap_cb(CGEventTapProxy proxy, CGEventType type,
                                CGEventRef event, void *refcon) {
    (void)proxy;
    DetentAppController *ctrl = (__bridge DetentAppController *)refcon;
    if (!ctrl) return event;

    if (type == kCGEventTapDisabledByTimeout || type == kCGEventTapDisabledByUserInput) {
        if (ctrl->_tap) CGEventTapEnable(ctrl->_tap, true);
        return event;
    }

    if (CGEventGetIntegerValueField(event, kCGEventSourceUserData) == DETENT_MAGIC_TAG) {
        return event;
    }

    int32_t pid = 0;
    char bundle[160];
    char name[128];
    CGPoint loc = CGEventGetLocation(event);
    uint64_t now = detent_now_ms();
    bool needs_tick = false;

    if (type == kCGEventScrollWheel) {
        // Leave genuine trackpad / already-phased gestures untouched
        if (CGEventGetIntegerValueField(event, kCGScrollWheelEventScrollPhase) != 0 ||
            CGEventGetIntegerValueField(event, kCGScrollWheelEventMomentumPhase) != 0) {
            return event;
        }
        // Use FixedPtDeltaAxis1/2 (1/10th pixel = un-inflated sub-line ticks: ~0.1 per 8x micro-tick, ~1.0 per detent)
        double dy = CGEventGetDoubleValueField(event, kCGScrollWheelEventFixedPtDeltaAxis1);
        double dx = CGEventGetDoubleValueField(event, kCGScrollWheelEventFixedPtDeltaAxis2);
        if (dy == 0.0 && dx == 0.0) {
            dy = (double)CGEventGetIntegerValueField(event, kCGScrollWheelEventPointDeltaAxis1) / 10.0;
            dx = (double)CGEventGetIntegerValueField(event, kCGScrollWheelEventPointDeltaAxis2) / 10.0;
        }
        if (dy == 0.0 && dx == 0.0) {
            dy = (double)CGEventGetIntegerValueField(event, kCGScrollWheelEventDeltaAxis1);
            dx = (double)CGEventGetIntegerValueField(event, kCGScrollWheelEventDeltaAxis2);
        }
        bool hi_res = (fabs(dy) > 0.0 && fabs(dy) < 0.9)
                   || CGEventGetIntegerValueField(event, kCGScrollWheelEventIsContinuous) != 0;
        uint32_t mods = mods_from_flags(CGEventGetFlags(event));
        resolve_app_for_event(event, &pid, bundle, sizeof(bundle), name, sizeof(name));

        if (ctrl->_cbs.on_wheel) {
            bool consume = ctrl->_cbs.on_wheel(ctrl->_ctx, dx, dy, hi_res, mods,
                                               pid, bundle, name, loc.x, loc.y, now, &needs_tick);
            if (needs_tick) [ctrl ensureDisplayLinkRunning];
            if (consume) return NULL;
        }
        return event;
    }

    if (type == kCGEventOtherMouseDown || type == kCGEventOtherMouseUp) {
        int64_t btn = CGEventGetIntegerValueField(event, kCGMouseEventButtonNumber);
        if (btn == 2 && ctrl->_cbs.on_middle_button) {
            bool pressed = (type == kCGEventOtherMouseDown);
            resolve_app_for_event(event, &pid, bundle, sizeof(bundle), name, sizeof(name));
            bool consume = ctrl->_cbs.on_middle_button(ctrl->_ctx, pressed, pid, bundle, name,
                                                       loc.x, loc.y, now, &needs_tick);
            ctrl->_middleDragging = pressed && consume;
            if (needs_tick) [ctrl ensureDisplayLinkRunning];
            if (consume) return NULL;
        }
        return event;
    }

    if (type == kCGEventOtherMouseDragged && ctrl->_middleDragging && ctrl->_cbs.on_pointer_move) {
        double dx = (double)CGEventGetIntegerValueField(event, kCGMouseEventDeltaX);
        double dy = (double)CGEventGetIntegerValueField(event, kCGMouseEventDeltaY);
        resolve_app_for_event(event, &pid, bundle, sizeof(bundle), name, sizeof(name));
        bool consume = ctrl->_cbs.on_pointer_move(ctrl->_ctx, dx, dy, pid, bundle, name,
                                                  loc.x, loc.y, now, &needs_tick);
        if (needs_tick) [ctrl ensureDisplayLinkRunning];
        if (consume) return NULL;
        return event;
    }

    if (type == kCGEventMouseMoved && ctrl->_gestureHeld && ctrl->_cbs.on_pointer_move) {
        double dx = (double)CGEventGetIntegerValueField(event, kCGMouseEventDeltaX);
        double dy = (double)CGEventGetIntegerValueField(event, kCGMouseEventDeltaY);
        if (dx != 0.0 || dy != 0.0) {
            resolve_app_for_event(event, &pid, bundle, sizeof(bundle), name, sizeof(name));
            bool consume = ctrl->_cbs.on_pointer_move(ctrl->_ctx, dx, dy, pid, bundle, name,
                                                      loc.x, loc.y, now, &needs_tick);
            if (needs_tick) [ctrl ensureDisplayLinkRunning];
            if (consume) return NULL;
        }
    }

    return event;
}

static NSImage *make_tray_icon(BOOL paused) {
    NSSize sz = NSMakeSize(16, 16);
    NSImage *img = [[NSImage alloc] initWithSize:sz];
    [img lockFocus];
    [[NSColor labelColor] setStroke];
    NSBezierPath *body = [NSBezierPath bezierPathWithRoundedRect:NSMakeRect(4.2, 1.8, 7.6, 12.4)
                                                         xRadius:3.8
                                                         yRadius:3.8];
    [body setLineWidth:1.35];
    [body stroke];

    if (!paused) {
        NSBezierPath *wheel = [NSBezierPath bezierPath];
        [wheel moveToPoint:NSMakePoint(8.0, 11.4)];
        [wheel lineToPoint:NSMakePoint(8.0, 8.2)];
        [wheel setLineWidth:1.7];
        [wheel setLineCapStyle:NSLineCapStyleRound];
        [wheel stroke];
    } else {
        NSBezierPath *slash = [NSBezierPath bezierPath];
        [slash moveToPoint:NSMakePoint(2.5, 2.5)];
        [slash lineToPoint:NSMakePoint(13.5, 13.5)];
        [slash setLineWidth:1.35];
        [slash stroke];
    }
    [img unlockFocus];
    [img setTemplate:YES];
    return img;
}

@implementation DetentAppController

- (void)setupTray {
    if (!_showTray) return;
    _statusItem = [[NSStatusBar systemStatusBar] statusItemWithLength:NSVariableStatusItemLength];
    _statusItem.button.image = make_tray_icon(NO);
    _statusItem.button.toolTip = @"detent — mouse daemon active";

    NSMenu *menu = [[NSMenu alloc] init];
    _deviceMenuItem = [[NSMenuItem alloc] initWithTitle:@"detent · Active" action:nil keyEquivalent:@""];
    _deviceMenuItem.enabled = NO;
    [menu addItem:_deviceMenuItem];

    _appMenuItem = [[NSMenuItem alloc] initWithTitle:@"Configured via ~/.config/detent/config.toml" action:nil keyEquivalent:@""];
    _appMenuItem.enabled = NO;
    [menu addItem:_appMenuItem];

    [menu addItem:[NSMenuItem separatorItem]];

    _pauseMenuItem = [[NSMenuItem alloc] initWithTitle:@"Pause detent" action:@selector(onPauseClick:) keyEquivalent:@""];
    _pauseMenuItem.target = self;
    [menu addItem:_pauseMenuItem];

    NSMenuItem *reloadItem = [[NSMenuItem alloc] initWithTitle:@"Reload config.toml" action:@selector(onReloadClick:) keyEquivalent:@""];
    reloadItem.target = self;
    [menu addItem:reloadItem];

    NSMenuItem *openItem = [[NSMenuItem alloc] initWithTitle:@"Reveal config folder…" action:@selector(onOpenConfigClick:) keyEquivalent:@""];
    openItem.target = self;
    [menu addItem:openItem];

    [menu addItem:[NSMenuItem separatorItem]];

    NSMenuItem *quitItem = [[NSMenuItem alloc] initWithTitle:@"Quit detent" action:@selector(onQuitClick:) keyEquivalent:@"q"];
    quitItem.target = self;
    [menu addItem:quitItem];

    _statusItem.menu = menu;
}

- (void)onPauseClick:(id)sender {
    (void)sender;
    if (_cbs.on_tray_toggle_pause) {
        bool now_paused = _cbs.on_tray_toggle_pause(_ctx);
        [self updateTrayDevice:nil app:nil paused:now_paused ? YES : NO];
    }
}

- (void)onReloadClick:(id)sender {
    (void)sender;
    if (_cbs.on_tray_reload) _cbs.on_tray_reload(_ctx);
}

- (void)onOpenConfigClick:(id)sender {
    (void)sender;
    if (_cbs.on_tray_open_config) _cbs.on_tray_open_config(_ctx);
}

- (void)onQuitClick:(id)sender {
    (void)sender;
    if (_cbs.on_tray_quit) _cbs.on_tray_quit(_ctx);
    [self shutdown];
}

- (void)onSystemWake:(NSNotification *)note {
    (void)note;
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(600 * NSEC_PER_MSEC)),
                   dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{
        ptr_reapply();
    });
    if (_cbs.on_wake) {
        if (_tap) _cbs.on_wake(_ctx);
    }
}

- (void)installEventTap {
    if (_tap) return;
    CGEventMask mask = CGEventMaskBit(kCGEventScrollWheel)
                     | CGEventMaskBit(kCGEventOtherMouseDown)
                     | CGEventMaskBit(kCGEventOtherMouseUp)
                     | CGEventMaskBit(kCGEventOtherMouseDragged)
                     | CGEventMaskBit(kCGEventMouseMoved);

    CFMachPortRef tap = CGEventTapCreate(
        kCGSessionEventTap,
        kCGHeadInsertEventTap,
        kCGEventTapOptionDefault,
        mask,
        detent_tap_cb,
        (__bridge void *)self
    );
    if (!tap) return;
    _tap = tap;
    _tapSource = CFMachPortCreateRunLoopSource(kCFAllocatorDefault, tap, 0);
    CFRunLoopAddSource(CFRunLoopGetMain(), _tapSource, kCFRunLoopCommonModes);
    CGEventTapEnable(tap, true);

    if (_cbs.on_tap_ready) {
        _cbs.on_tap_ready(_ctx);
    }
}

- (void)setupDisplayLink {
    if (_displayLink) return;
    if (CVDisplayLinkCreateWithActiveCGDisplays(&_displayLink) == kCVReturnSuccess && _displayLink) {
        CVDisplayLinkSetOutputCallback(_displayLink, display_link_cb, (__bridge void *)self);
    }
}

- (void)ensureDisplayLinkRunning {
    if (!_displayLink) [self setupDisplayLink];
    if (_displayLink && !CVDisplayLinkIsRunning(_displayLink)) {
        _lastTickMs = detent_now_ms();
        CVDisplayLinkStart(_displayLink);
    }
}

- (void)stopDisplayLink {
    if (_displayLink && CVDisplayLinkIsRunning(_displayLink)) {
        CVDisplayLinkStop(_displayLink);
    }
}

- (void)startWithPrompt:(BOOL)prompt {
    [self setupTray];
    [self setupDisplayLink];

    NSNotificationCenter *wnc = [[NSWorkspace sharedWorkspace] notificationCenter];
    [wnc addObserver:self selector:@selector(onSystemWake:) name:NSWorkspaceDidWakeNotification object:nil];

    _mouseWatcher = IOHIDManagerCreate(kCFAllocatorDefault, kIOHIDOptionsTypeNone);
    if (_mouseWatcher) {
        NSDictionary *match = @{
            @kIOHIDDeviceUsagePageKey: @(kHIDPage_GenericDesktop),
            @kIOHIDDeviceUsageKey: @(kHIDUsage_GD_Mouse),
        };
        IOHIDManagerSetDeviceMatching(_mouseWatcher, (__bridge CFDictionaryRef)match);
        IOHIDManagerRegisterDeviceMatchingCallback(_mouseWatcher, ptr_mouse_matched_cb, NULL);
        IOHIDManagerScheduleWithRunLoop(_mouseWatcher, CFRunLoopGetMain(), kCFRunLoopDefaultMode);
        // Matching only; never seize or open devices for input.
        IOHIDManagerOpen(_mouseWatcher, kIOHIDOptionsTypeNone);
    }

    if (AXIsProcessTrusted()) {
        [self installEventTap];
    } else {
        fprintf(stderr, "[detent] Waiting for Accessibility permission for Detent.app\n");
        if (prompt) {
            detent_macos_ax_trusted(true);
        }
        __weak typeof(self) weakSelf = self;
        _trustTimer = [NSTimer scheduledTimerWithTimeInterval:1.0 repeats:YES block:^(NSTimer *timer) {
            DetentAppController *s = weakSelf;
            if (!s) { [timer invalidate]; return; }
            if (AXIsProcessTrusted()) {
                [timer invalidate];
                s->_trustTimer = nil;
                [s installEventTap];
            }
        }];
    }
}

- (void)updateTrayDevice:(NSString *)devLine app:(NSString *)appLine paused:(BOOL)paused {
    _paused = paused;
    if (!_statusItem) return;
    dispatch_async(dispatch_get_main_queue(), ^{
        self->_statusItem.button.image = make_tray_icon(paused);
        if (devLine) self->_deviceMenuItem.title = devLine;
        if (appLine) self->_appMenuItem.title = appLine;
        self->_pauseMenuItem.title = paused ? @"Resume detent" : @"Pause detent";
    });
}

- (void)shutdown {
    [self stopDisplayLink];
    if (_mouseWatcher) {
        IOHIDManagerUnscheduleFromRunLoop(_mouseWatcher, CFRunLoopGetMain(), kCFRunLoopDefaultMode);
        IOHIDManagerClose(_mouseWatcher, kIOHIDOptionsTypeNone);
        CFRelease(_mouseWatcher);
        _mouseWatcher = NULL;
    }
    if (_displayLink) {
        CVDisplayLinkRelease(_displayLink);
        _displayLink = NULL;
    }
    if (_trustTimer) {
        [_trustTimer invalidate];
        _trustTimer = nil;
    }
    if (_tap) {
        CGEventTapEnable(_tap, false);
        if (_tapSource) {
            CFRunLoopRemoveSource(CFRunLoopGetMain(), _tapSource, kCFRunLoopCommonModes);
            CFRelease(_tapSource);
            _tapSource = NULL;
        }
        CFRelease(_tap);
        _tap = NULL;
    }
    [[[NSWorkspace sharedWorkspace] notificationCenter] removeObserver:self];
    [NSApp stop:nil];
    NSEvent *wakeup = [NSEvent otherEventWithType:NSEventTypeApplicationDefined
                                         location:NSZeroPoint
                                    modifierFlags:0
                                        timestamp:0
                                     windowNumber:0
                                          context:nil
                                          subtype:0
                                            data1:0
                                            data2:0];
    [NSApp postEvent:wakeup atStart:YES];
}

@end


void detent_macos_set_gesture_held(bool held) {
    if (g_controller) {
        g_controller->_gestureHeld = held ? YES : NO;
    }
}

void detent_macos_request_tick_start(void) {
    if (g_controller) {
        dispatch_async(dispatch_get_main_queue(), ^{
            [g_controller ensureDisplayLinkRunning];
        });
    }
}

void detent_macos_tray_update(const char *device_line, const char *app_line, bool paused) {
    if (!g_controller) return;
    NSString *d = device_line ? [NSString stringWithUTF8String:device_line] : nil;
    NSString *a = app_line ? [NSString stringWithUTF8String:app_line] : nil;
    [g_controller updateTrayDevice:d app:a paused:paused ? YES : NO];
}

void detent_macos_stop_loop(void) {
    if (g_controller) {
        dispatch_async(dispatch_get_main_queue(), ^{
            [g_controller shutdown];
        });
    }
}

int32_t detent_macos_run_loop(const DetentCallbacks *cbs, void *ctx, bool show_tray, bool prompt_ax) {
    if (!cbs) return -1;
    @autoreleasepool {
        NSApplication *app = [NSApplication sharedApplication];
        [app setActivationPolicy:NSApplicationActivationPolicyAccessory];

        DetentAppController *ctrl = [[DetentAppController alloc] init];
        ctrl->_cbs = *cbs;
        ctrl->_ctx = ctx;
        ctrl->_showTray = show_tray ? YES : NO;
        g_controller = ctrl;

        // Trap SIGTERM & SIGINT so `launchctl bootout` runs clean shutdown & releases HID++ 8x/divert mode
        signal(SIGTERM, SIG_IGN);
        signal(SIGINT, SIG_IGN);
        dispatch_source_t sigterm = dispatch_source_create(DISPATCH_SOURCE_TYPE_SIGNAL, SIGTERM, 0, dispatch_get_main_queue());
        dispatch_source_set_event_handler(sigterm, ^{ [ctrl shutdown]; });
        dispatch_resume(sigterm);
        dispatch_source_t sigint = dispatch_source_create(DISPATCH_SOURCE_TYPE_SIGNAL, SIGINT, 0, dispatch_get_main_queue());
        dispatch_source_set_event_handler(sigint, ^{ [ctrl shutdown]; });
        dispatch_resume(sigint);

        [ctrl startWithPrompt:prompt_ax ? YES : NO];
        [app run];

        dispatch_source_cancel(sigterm);
        dispatch_source_cancel(sigint);
        g_controller = nil;
    }
    return 0;
}
