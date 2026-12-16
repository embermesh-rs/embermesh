// Runs ZephCore 1.19.1's ZephyrFsChunks on its host littlefs and prints, per scenario, every
// file of the volume as "name size fnv1a64" so the Rust implementation can be compared byte
// for byte. Records: the Rust test's person(i, rev) with a zero "unused" byte.
#include "host_fs.h"
#include "ZephyrFsChunks.h"
#include <zephyr/fs/fs.h>
#include <array>
#include <cstdio>
#include <cstring>
#include <string>
#include <vector>
#include <algorithm>

constexpr size_t REC = 152;
constexpr const char *BASE = "/lfs/contacts3";
using Rec = std::array<uint8_t, REC>;
using List = std::vector<Rec>;

static Rec person(uint32_t id, uint8_t rev) {
    Rec r;
    for (size_t k = 0; k < REC; k++) r[k] = (uint8_t)(k * 13 + rev * 31);
    std::memcpy(r.data(), &id, 4);
    r[64] = (uint8_t)(1 + id % 3);
    r[66] = 0;
    return r;
}
static List people(uint32_t n, uint8_t rev) { List l; for (uint32_t i = 0; i < n; i++) l.push_back(person(i, rev)); return l; }

static bool nextRec(void *ctx, uint32_t *pos, uint8_t *rec) {
    auto *l = static_cast<const List *>(ctx);
    if (*pos >= l->size()) return false;
    std::memcpy(rec, (*l)[*pos].data(), REC); (*pos)++; return true;
}
static void save(const List &l) { uint32_t c; if (!zephcore_chunks_save(BASE, REC, nextRec, const_cast<List *>(&l), &c)) { puts("SAVE FAILED"); } }
static void writeBase(const List &l) {
    fs_file_t f; fs_file_t_init(&f);
    fs_open(&f, BASE, FS_O_CREATE | FS_O_WRITE);
    for (auto &r : l) fs_write(&f, r.data(), REC);
    fs_sync(&f); fs_close(&f);
}
static uint64_t fnv(const std::vector<uint8_t> &d) { uint64_t h = 14695981039346656037ull; for (auto b : d) { h ^= b; h *= 1099511628211ull; } return h; }
static void dump(const char *name) {
    printf("== %s\n", name);
    std::vector<std::string> names;
    for (int i = 0; i < 40; i++) { char p[64]; snprintf(p, sizeof p, "/lfs/contacts3.%03d", i); names.push_back(p); }
    names.push_back(BASE); names.push_back("/lfs/contacts3.mig");
    for (auto &n : names) {
        fs_dirent e; if (fs_stat(n.c_str(), &e) != 0) continue;
        std::vector<uint8_t> d(e.size); fs_file_t f; fs_file_t_init(&f);
        fs_open(&f, n.c_str(), FS_O_READ); if (e.size) fs_read(&f, d.data(), e.size); fs_close(&f);
        printf("%s %zu %016llx\n", n.c_str() + 5, (size_t)e.size, (unsigned long long)fnv(d));
    }
}
static std::vector<uint32_t> loaded;
static bool sink(void *, const uint8_t *rec) { uint32_t id; std::memcpy(&id, rec, 4); loaded.push_back(id); return true; }
static void printLoad(const char *tag) {
    loaded.clear();
    zephcore_chunks_load(BASE, REC, sink, nullptr);
    printf("%s", tag);
    for (size_t i = 0; i < loaded.size();) {
        size_t j = i; while (j + 1 < loaded.size() && loaded[j + 1] == loaded[j] + 1) j++;
        printf(" %u-%u", loaded[i], loaded[j]); i = j + 1;
    }
    printf("\n");
}
static void dumpAll() {
    std::vector<std::string> names;
    for (int i = 0; i < 40; i++) { char p[64]; snprintf(p, sizeof p, "/lfs/contacts3.%03d", i); names.push_back(p); names.push_back(std::string(p) + ".tmp"); }
    names.push_back(BASE); names.push_back("/lfs/contacts3.mig");
    for (auto &n : names) {
        fs_dirent e; if (fs_stat(n.c_str(), &e) != 0) continue;
        std::vector<uint8_t> d(e.size); fs_file_t f; fs_file_t_init(&f);
        fs_open(&f, n.c_str(), FS_O_READ); if (e.size) fs_read(&f, d.data(), e.size); fs_close(&f);
        printf("file %s %zu %016llx\n", n.c_str() + 5, (size_t)e.size, (unsigned long long)fnv(d));
    }
}
// States file: "state <n>", then "file <name> <ranges or ->" lines, then "end". Each file is
// whole person(id, 0) records, the ranges being their ids. Prints what ZephCore's load returns,
// then what its migrate leaves and loads.
static int runStates(const char *path) {
    FILE *in = fopen(path, "r"); if (!in) { perror("states"); return 1; }
    char line[4096];
    while (fgets(line, sizeof line, in)) {
        char name[128]; unsigned n;
        if (sscanf(line, "state %u", &n) == 1) { host_fs_format(); printf("== state %u\n", n); continue; }
        if (!strncmp(line, "end", 3)) {
            printLoad("load"); zephcore_chunks_migrate(BASE, REC); dumpAll(); printLoad("after"); continue;
        }
        if (sscanf(line, "file %127s", name) == 1) {
            char *rest = line + 5 + strlen(name);
            std::vector<uint8_t> data;
            for (char *tok = strtok(rest, " \n"); tok; tok = strtok(nullptr, " \n")) {
                if (tok[0] == '-') break;
                unsigned a, b; if (sscanf(tok, "%u-%u", &a, &b) != 2) { a = b = atoi(tok); }
                for (unsigned i = a; i <= b; i++) { Rec r = person(i, 0); data.insert(data.end(), r.begin(), r.end()); }
            }
            std::string full = std::string("/lfs/") + name;
            fs_file_t f; fs_file_t_init(&f);
            fs_open(&f, full.c_str(), FS_O_CREATE | FS_O_WRITE);
            if (!data.empty()) fs_write(&f, data.data(), data.size());
            fs_sync(&f); fs_close(&f);
        }
    }
    fclose(in);
    return 0;
}
int main(int argc, char **argv) {
    if (argc > 1) return runStates(argv[1]);
    host_fs_format(); save(people(350, 0)); dump("save350");
    { List l = people(350, 0); l[200] = person(200, 3); save(l); dump("save350_edit200"); }
    { List l = people(350, 0); l.erase(l.begin() + 3); save(l); dump("save349_delete3"); }
    save(people(20, 0)); dump("save20");
    save(List{}); dump("save0");
    save(people(52, 0)); dump("save52");
    for (uint32_t n : {0u, 1u, 26u, 27u, 350u, 500u}) {
        host_fs_format(); writeBase(people(n, 0)); zephcore_chunks_migrate(BASE, REC);
        char t[32]; snprintf(t, sizeof t, "migrate%u", n); dump(t);
    }
    // stale chunks older than a single file
    host_fs_format(); save(people(60, 1)); writeBase(people(30, 2)); zephcore_chunks_migrate(BASE, REC); dump("stale");
    return 0;
}
