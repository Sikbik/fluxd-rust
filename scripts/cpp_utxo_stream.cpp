// Offline test helper for cpp_utxo_commitment.py. This is built separately
// from the daemon. LevelDB can modify its input even during an iterator scan.
// Only accept the disposable private copy prepared by the Python wrapper.
#include <leveldb/db.h>
#include <leveldb/iterator.h>

#include <cstdint>
#include <iostream>
#include <memory>
#include <string>

int main(int argc, char **argv) {
    if (argc != 2 || std::string(argv[1]) != "--read-temporary-copy")
        return 2;

    leveldb::Options options;
    options.create_if_missing = false;
    options.paranoid_checks = true;
    options.max_open_files = 64;
    leveldb::DB *raw = nullptr;
    auto status = leveldb::DB::Open(options, "chainstate-copy", &raw);
    if (!status.ok()) {
        std::cerr << status.ToString() << '\n';
        return 2;
    }
    std::unique_ptr<leveldb::DB> db(raw);
    leveldb::ReadOptions read;
    read.verify_checksums = true;
    read.fill_cache = false;
    std::string tip;
    if (!db->Get(read, "B", &tip).ok() || tip.size() != 32)
        return 2;
    std::cout.write(tip.data(), tip.size());

    std::unique_ptr<leveldb::Iterator> it(db->NewIterator(read));
    for (it->Seek("c"); it->Valid() && it->key().starts_with("c"); it->Next()) {
        const auto key = it->key();
        const auto value = it->value();
        if (key.size() != 33 || value.size() == 0 || value.size() > (16u << 20))
            return 2;
        std::cout.write(key.data() + 1, 32);
        for (unsigned shift = 0; shift < 32; shift += 8)
            std::cout.put(static_cast<char>((value.size() >> shift) & 255));
        std::cout.write(value.data(), value.size());
        if (!std::cout)
            return 2;
    }
    if (!it->status().ok()) {
        std::cerr << it->status().ToString() << '\n';
        return 2;
    }
    return std::cout.flush() ? 0 : 2;
}
