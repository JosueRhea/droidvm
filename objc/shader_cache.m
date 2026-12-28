// Makes macOS's on-disk Metal compiler cache work for ANGLE's shaders.
//
// ANGLE emits a shader's top-level structs in a random order on every run, so the same shader never
// has the same source text twice and Metal recompiles it (~70 ms each, ~5 s of an Android boot).
// We key each source by its text with top-level structs sorted, remember the first text compiled
// for a key, and hand Metal that text again next time, which its own cache then recognises.
//
// Struct order is the only difference ignored: every other line, and its order, is in the key.

#import <CommonCrypto/CommonDigest.h>
#import <Metal/Metal.h>
#import <objc/runtime.h>
#include <stdatomic.h>

typedef id<MTLLibrary> (*NewLibraryFn)(id, SEL, NSString *, MTLCompileOptions *, NSError **);

static NewLibraryFn g_new_library = NULL;
static NSString *g_dir = nil;

static const NSUInteger MAX_ENTRIES = 8192;

static NSString *cache_key(NSString *source) {
    NSMutableArray<NSString *> *fixed = [NSMutableArray array];
    NSMutableArray<NSString *> *structs = [NSMutableArray array];
    NSMutableArray<NSString *> *current = nil;
    NSString *previous = @"";
    for (NSString *line in [source componentsSeparatedByString:@"\n"]) {
        if (!current && [line hasPrefix:@"struct "] && ![line containsString:@";"] &&
            ![previous hasPrefix:@"template"]) {
            current = [NSMutableArray array];
        }
        if (current) {
            [current addObject:line];
            if ([line hasPrefix:@"};"]) {
                [structs addObject:[current componentsJoinedByString:@"\n"]];
                current = nil;
            }
        } else if (line.length > 0) {
            [fixed addObject:line];
        }
        previous = line;
    }
    if (current) return nil; // not the layout we know: leave it alone

    [structs sortUsingSelector:@selector(compare:)];
    [fixed addObject:@"\n--- structs ---"];
    [fixed addObjectsFromArray:structs];
    NSData *data = [[fixed componentsJoinedByString:@"\n"] dataUsingEncoding:NSUTF8StringEncoding];
    unsigned char digest[CC_SHA256_DIGEST_LENGTH];
    CC_SHA256(data.bytes, (CC_LONG)data.length, digest);
    NSMutableString *hex = [NSMutableString string];
    for (size_t i = 0; i < sizeof digest; i++) [hex appendFormat:@"%02x", digest[i]];
    return hex;
}

static id<MTLLibrary> new_library(id self, SEL cmd, NSString *source, MTLCompileOptions *options,
                                  NSError **error) {
    @autoreleasepool {
        NSString *key = source ? cache_key(source) : nil;
        if (key) {
            NSString *path = [g_dir stringByAppendingPathComponent:key];
            NSString *known = [NSString stringWithContentsOfFile:path
                                                        encoding:NSUTF8StringEncoding
                                                           error:nil];
            if (known && [cache_key(known) isEqualToString:key]) {
                id<MTLLibrary> library = g_new_library(self, cmd, known, options, nil);
                if (library) return library;
            } else {
                [source writeToFile:path atomically:YES encoding:NSUTF8StringEncoding error:nil];
            }
        }
    }
    return g_new_library(self, cmd, source, options, error);
}

/// Call once, before any Metal shader is compiled.
void droidvm_shader_cache_install(const char *dir_utf8) {
    @autoreleasepool {
        id<MTLDevice> device = MTLCreateSystemDefaultDevice();
        Method method = device ? class_getInstanceMethod(
                                     [device class], @selector(newLibraryWithSource:options:error:))
                               : NULL;
        if (!method || g_new_library) return;

        g_dir = [NSString stringWithUTF8String:dir_utf8];
        NSFileManager *fm = [NSFileManager defaultManager];
        if ([fm contentsOfDirectoryAtPath:g_dir error:nil].count > MAX_ENTRIES) {
            [fm removeItemAtPath:g_dir error:nil];
        }
        if (![fm createDirectoryAtPath:g_dir
                withIntermediateDirectories:YES
                                 attributes:nil
                                      error:nil]) {
            return;
        }
        g_new_library = (NewLibraryFn)method_getImplementation(method);
        method_setImplementation(method, (IMP)new_library);
    }
}
