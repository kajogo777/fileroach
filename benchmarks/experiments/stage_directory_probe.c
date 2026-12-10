/* Compare just the staging-directory and per-file durability primitives. */
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

enum { FILES = 100, OLD_SIZE = 10240, NEW_SIZE = 14336 };

static void check(int okay, const char *operation) {
    if (!okay) {
        perror(operation);
        exit(1);
    }
}

static void path(char *out, const char *directory, int number) {
    snprintf(out, 64, "/work/%s/%03d", directory, number);
}

static void contents(char *data, int number, int size) {
    memset(data, 'a' + number % 20, OLD_SIZE);
    if (size > OLD_SIZE)
        memset(data + OLD_SIZE, 'A' + number % 20, size - OLD_SIZE);
}

static void write_file(const char *name, int number, int size, int barrier) {
    char data[NEW_SIZE];
    contents(data, number, size);
    int file = open(name, O_WRONLY | O_CREAT | O_EXCL, 0600);
    check(file >= 0, "open payload");
    check(write(file, data, size) == size, "write payload");
    if (barrier)
        check(fsync(file) == 0, "sync payload");
    check(close(file) == 0, "close payload");
}

static void sync_dir(const char *name) {
    int directory = open(name, O_RDONLY | O_DIRECTORY);
    check(directory >= 0, "open directory");
    check(fsync(directory) == 0, "sync directory");
    check(close(directory) == 0, "close directory");
}

static void prepare(void) {
    check(mkdir("/work/live", 0700) == 0, "mkdir live");
    check(mkdir("/work/staging", 0700) == 0, "mkdir staging");
    for (int i = 0; i < FILES; ++i) {
        char live[64];
        path(live, "live", i);
        write_file(live, i, OLD_SIZE, 1);
    }
    sync_dir("/work/live");
    sync_dir("/work");
}

static void cut(const char *mode) {
    int individual = !strcmp(mode, "cut-file-and-directory");
    for (int i = 0; i < FILES; ++i) {
        char stage[64];
        path(stage, "staging", i);
        write_file(stage, i, NEW_SIZE, individual);
    }
    sync_dir("/work/staging");
    for (int i = 0; i < FILES; ++i) {
        char stage[64], live[64];
        path(stage, "staging", i);
        path(live, "live", i);
        check(rename(stage, live) == 0, "publish file");
    }
    if (!strcmp(mode, "cut-stage-directory-twice") || individual)
        sync_dir("/work/staging");
    if (individual)
        sync_dir("/work/live");
}

static void check_files(void) {
    int old = 0, updated = 0, bad = 0, missing = 0;
    for (int i = 0; i < FILES; ++i) {
        char live[64], actual[NEW_SIZE + 1], expected[NEW_SIZE];
        path(live, "live", i);
        int file = open(live, O_RDONLY);
        if (file < 0 && errno == ENOENT) {
            ++missing;
            continue;
        }
        check(file >= 0, "read live file");
        size_t size = 0;
        while (size < sizeof(actual)) {
            ssize_t n = read(file, actual + size, sizeof(actual) - size);
            check(n >= 0, "read live bytes");
            if (n == 0)
                break;
            size += n;
        }
        check(close(file) == 0, "close live file");
        contents(expected, i, NEW_SIZE);
        if (size == OLD_SIZE && !memcmp(actual, expected, OLD_SIZE))
            ++old;
        else if (size == NEW_SIZE && !memcmp(actual, expected, NEW_SIZE))
            ++updated;
        else
            ++bad;
    }
    printf("RESULT {\"original\":%d,\"updated\":%d,\"wrong_bytes\":%d,\"missing\":%d}\n",
           old, updated, bad, missing);
}

int main(int argc, char **argv) {
    if (argc != 2)
        return 2;
    if (!strcmp(argv[1], "prepare"))
        prepare();
    else if (!strncmp(argv[1], "cut-", 4))
        cut(argv[1]);
    else if (!strncmp(argv[1], "check-", 6))
        check_files();
    else
        return 2;
    return 0;
}
