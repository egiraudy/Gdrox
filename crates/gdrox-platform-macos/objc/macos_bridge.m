// Copyright 2026 The Gdrox Contributors
// SPDX-License-Identifier: Apache-2.0
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

#import <Foundation/Foundation.h>
#import <Network/Network.h>
#import <IOKit/ps/IOPowerSources.h>
#import <IOKit/ps/IOPSKeys.h>
#include <stdatomic.h>
#include <stdint.h>

typedef int (*gdrox_coord_read_cb)(void *ctx, const char *coordinated_path);
typedef int (*gdrox_coord_write_cb)(void *ctx, const char *coordinated_path);
typedef int (*gdrox_coord_move_cb)(void *ctx, const char *from_path, const char *to_path);

// Status codes returned by coordination helpers:
//  0: callback executed; `*cb_rc` holds callback return value
// -1: invalid arguments or coordination error
// -2: coordination timed out / cancelled (caller should treat as Busy)

static _Atomic int g_nw_started = 0;
static _Atomic int g_nw_online = 1;
static _Atomic int g_nw_metered = 0;
static nw_path_monitor_t g_nw_monitor = nil;
static dispatch_queue_t g_nw_queue = nil;

void gdrox_nw_monitor_start(void) {
    int expected = 0;
    if (!atomic_compare_exchange_strong(&g_nw_started, &expected, 1)) {
        return;
    }
    g_nw_queue = dispatch_queue_create("com.gdrox.nw_path_monitor", DISPATCH_QUEUE_SERIAL);
    g_nw_monitor = nw_path_monitor_create();
    nw_path_monitor_set_queue(g_nw_monitor, g_nw_queue);
    nw_path_monitor_set_update_handler(g_nw_monitor, ^(nw_path_t path) {
        nw_path_status_t st = nw_path_get_status(path);
        int online = (st == nw_path_status_satisfied || st == nw_path_status_satisfiable) ? 1 : 0;
        int metered = (nw_path_is_expensive(path) || nw_path_is_constrained(path)) ? 1 : 0;
        atomic_store(&g_nw_online, online);
        atomic_store(&g_nw_metered, metered);
    });
    nw_path_monitor_start(g_nw_monitor);
}

void gdrox_nw_monitor_get(int *out_online, int *out_metered) {
    gdrox_nw_monitor_start();
    if (out_online) {
        *out_online = atomic_load(&g_nw_online);
    }
    if (out_metered) {
        *out_metered = atomic_load(&g_nw_metered);
    }
}

int gdrox_power_is_on_battery(void) {
    CFTypeRef blob = IOPSCopyPowerSourcesInfo();
    if (!blob) {
        return 0;
    }
    CFStringRef source_type = IOPSGetProvidingPowerSourceType(blob);
    int on_battery = 0;
    if (source_type != NULL &&
        CFStringCompare(source_type, CFSTR(kIOPSBatteryPowerValue), 0) == kCFCompareEqualTo) {
        on_battery = 1;
    }
    CFRelease(blob);
    return on_battery;
}

static const uint64_t kGdroxDefaultTimeoutMs = 5000;
static const uint64_t kGdroxMaxTimeoutMs = 300000;

@interface GdroxTimeoutFlag : NSObject {
@public
    _Atomic int fired;
}
@end

@implementation GdroxTimeoutFlag
- (instancetype)init {
    self = [super init];
    if (self) {
        atomic_init(&self->fired, 0);
    }
    return self;
}
@end

static uint64_t clamp_timeout_ms(uint64_t timeout_ms) {
    if (timeout_ms == 0) {
        return kGdroxDefaultTimeoutMs;
    }
    if (timeout_ms > kGdroxMaxTimeoutMs) {
        return kGdroxMaxTimeoutMs;
    }
    return timeout_ms;
}

static dispatch_source_t schedule_cancel_timer(NSFileCoordinator *coordinator, uint64_t timeout_ms, GdroxTimeoutFlag *flag) {
    uint64_t clamped_ms = clamp_timeout_ms(timeout_ms);
    uint64_t leeway_ns = (clamped_ms < 10 ? 1 : 10) * NSEC_PER_MSEC;
    dispatch_queue_t q = dispatch_get_global_queue(QOS_CLASS_UTILITY, 0);
    dispatch_source_t timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, q);
    dispatch_source_set_timer(
        timer,
        dispatch_time(DISPATCH_TIME_NOW, (int64_t)(clamped_ms * NSEC_PER_MSEC)),
        DISPATCH_TIME_FOREVER,
        leeway_ns
    );
    // `flag` and `coordinator` are ARC-managed heap objects retained strongly by this block,
    // so an async timer callback racing with `dispatch_source_cancel` never touches stack memory.
    dispatch_source_set_event_handler(timer, ^{
        atomic_store(&flag->fired, 1);
        [coordinator cancel];
    });
    dispatch_resume(timer);
    return timer;
}

int gdrox_coordinate_read_without_changes(
    const char *path_utf8,
    uint64_t timeout_ms,
    gdrox_coord_read_cb cb,
    void *ctx,
    int *cb_rc
) {
    if (!path_utf8 || !cb) {
        return -1;
    }
    @autoreleasepool {
        NSString *nsPath = [NSString stringWithUTF8String:path_utf8];
        if (!nsPath) {
            return -1;
        }
        NSURL *url = [NSURL fileURLWithPath:nsPath];
        NSFileCoordinator *coordinator = [[NSFileCoordinator alloc] initWithFilePresenter:nil];
        __block int invoked = 0;
        __block int local_rc = 0;
        NSError *coordErr = nil;
        GdroxTimeoutFlag *timedOut = [[GdroxTimeoutFlag alloc] init];
        dispatch_source_t timer = schedule_cancel_timer(coordinator, timeout_ms, timedOut);

        [coordinator coordinateReadingItemAtURL:url
                                        options:NSFileCoordinatorReadingWithoutChanges
                                          error:&coordErr
                                     byAccessor:^(NSURL *newURL) {
            invoked = 1;
            const char *resolved = [newURL fileSystemRepresentation];
            local_rc = cb(ctx, resolved ? resolved : path_utf8);
        }];

        dispatch_source_cancel(timer);
        if (cb_rc) {
            *cb_rc = local_rc;
        }
        if (invoked) {
            return 0;
        }
        if (atomic_load(&timedOut->fired) ||
            (coordErr && [coordErr.domain isEqualToString:NSCocoaErrorDomain] && coordErr.code == NSUserCancelledError)) {
            return -2;
        }
        return -1;
    }
}

int gdrox_coordinate_write_for_replacing(
    const char *path_utf8,
    uint64_t timeout_ms,
    gdrox_coord_write_cb cb,
    void *ctx,
    int *cb_rc
) {
    if (!path_utf8 || !cb) {
        return -1;
    }
    @autoreleasepool {
        NSString *nsPath = [NSString stringWithUTF8String:path_utf8];
        if (!nsPath) {
            return -1;
        }
        NSURL *url = [NSURL fileURLWithPath:nsPath];
        NSFileCoordinator *coordinator = [[NSFileCoordinator alloc] initWithFilePresenter:nil];
        __block int invoked = 0;
        __block int local_rc = 0;
        NSError *coordErr = nil;
        GdroxTimeoutFlag *timedOut = [[GdroxTimeoutFlag alloc] init];
        dispatch_source_t timer = schedule_cancel_timer(coordinator, timeout_ms, timedOut);

        [coordinator coordinateWritingItemAtURL:url
                                        options:NSFileCoordinatorWritingForReplacing
                                          error:&coordErr
                                     byAccessor:^(NSURL *newURL) {
            invoked = 1;
            const char *resolved = [newURL fileSystemRepresentation];
            local_rc = cb(ctx, resolved ? resolved : path_utf8);
        }];

        dispatch_source_cancel(timer);
        if (cb_rc) {
            *cb_rc = local_rc;
        }
        if (invoked) {
            return 0;
        }
        if (atomic_load(&timedOut->fired) ||
            (coordErr && [coordErr.domain isEqualToString:NSCocoaErrorDomain] && coordErr.code == NSUserCancelledError)) {
            return -2;
        }
        return -1;
    }
}

int gdrox_coordinate_write_for_moving(
    const char *from_utf8,
    const char *to_utf8,
    uint64_t timeout_ms,
    gdrox_coord_move_cb cb,
    void *ctx,
    int *cb_rc
) {
    if (!from_utf8 || !to_utf8 || !cb) {
        return -1;
    }
    @autoreleasepool {
        NSString *nsFrom = [NSString stringWithUTF8String:from_utf8];
        NSString *nsTo = [NSString stringWithUTF8String:to_utf8];
        if (!nsFrom || !nsTo) {
            return -1;
        }
        NSURL *fromURL = [NSURL fileURLWithPath:nsFrom];
        NSURL *toURL = [NSURL fileURLWithPath:nsTo];
        NSFileCoordinator *coordinator = [[NSFileCoordinator alloc] initWithFilePresenter:nil];
        __block int invoked = 0;
        __block int local_rc = 0;
        NSError *coordErr = nil;
        GdroxTimeoutFlag *timedOut = [[GdroxTimeoutFlag alloc] init];
        dispatch_source_t timer = schedule_cancel_timer(coordinator, timeout_ms, timedOut);

        [coordinator coordinateWritingItemAtURL:fromURL
                                        options:NSFileCoordinatorWritingForMoving
                               writingItemAtURL:toURL
                                        options:NSFileCoordinatorWritingForReplacing
                                          error:&coordErr
                                     byAccessor:^(NSURL *newFrom, NSURL *newTo) {
            invoked = 1;
            const char *f = [newFrom fileSystemRepresentation];
            const char *t = [newTo fileSystemRepresentation];
            local_rc = cb(ctx, f ? f : from_utf8, t ? t : to_utf8);
            if (local_rc == 0) {
                [coordinator itemAtURL:newFrom didMoveToURL:newTo];
            }
        }];

        dispatch_source_cancel(timer);
        if (cb_rc) {
            *cb_rc = local_rc;
        }
        if (invoked) {
            return 0;
        }
        if (atomic_load(&timedOut->fired) ||
            (coordErr && [coordErr.domain isEqualToString:NSCocoaErrorDomain] && coordErr.code == NSUserCancelledError)) {
            return -2;
        }
        return -1;
    }
}
