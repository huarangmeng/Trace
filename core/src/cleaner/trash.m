#import <Foundation/Foundation.h>
#include <stdlib.h>
#include <string.h>

// OS adapter only: risk checks and choice of operation stay in Rust.
// Never fall back to permanent deletion when the volume has no trash support.
int trace_move_to_trash(const char *path, char **destination) {
    @autoreleasepool {
        NSURL *source = [NSURL fileURLWithFileSystemRepresentation:path isDirectory:NO relativeToURL:nil];
        NSURL *result = nil;
        NSError *error = nil;
        BOOL ok = [[NSFileManager new] trashItemAtURL:source resultingItemURL:&result error:&error];
        if (!ok) return -1;
        if (destination) {
            const char *target = result.fileSystemRepresentation;
            *destination = target ? strdup(target) : NULL;
        }
        return 0;
    }
}
