.PHONY: all runtime stage0 bootstrap test example bench clean

BUILD := build
CC := clang

all: bootstrap test example

$(BUILD):
	@mkdir -p $(BUILD)

runtime: $(BUILD)
	$(CC) -O3 -Iruntime -Iruntime/lmdb -c runtime/keel_rt.c -o $(BUILD)/keel_rt.o
	$(CC) -O3 -Iruntime/lmdb -Wno-unused-parameter -c runtime/lmdb/mdb.c -o $(BUILD)/lmdb_mdb.o
	$(CC) -O3 -Iruntime/lmdb -Wno-unused-parameter -c runtime/lmdb/midl.c -o $(BUILD)/lmdb_midl.o
	$(CC) -c runtime/keel_ctx_arm64.S -o $(BUILD)/keel_ctx_arm64.o
	ar rcs $(BUILD)/libkeel_rt.a $(BUILD)/keel_rt.o $(BUILD)/lmdb_mdb.o $(BUILD)/lmdb_midl.o $(BUILD)/keel_ctx_arm64.o

test-runtime: runtime
	$(CC) -O3 -Iruntime runtime/test_rt.c $(BUILD)/libkeel_rt.a -lsqlite3 -lm -lpthread -o $(BUILD)/test_rt
	./$(BUILD)/test_rt

stage0: runtime
	cargo build --release --manifest-path bootstrap/Cargo.toml
	cp bootstrap/target/release/keel0 $(BUILD)/keel0

bootstrap: stage0
	./$(BUILD)/keel0 build --release compiler/main.keel -o $(BUILD)/keel1
	./$(BUILD)/keel1 build --release compiler/main.keel -o $(BUILD)/keel2
	./$(BUILD)/keel1 emit-c compiler/main.keel -o $(BUILD)/stage1.c
	./$(BUILD)/keel2 emit-c compiler/main.keel -o $(BUILD)/stage2.c
	diff -u $(BUILD)/stage1.c $(BUILD)/stage2.c
	@echo "Bootstrap verified: Stage 1 == Stage 2 (bit-for-bit identical C11)"
	cp $(BUILD)/keel2 $(BUILD)/keel

test: bootstrap test-runtime
	python3 tests/safety_test.py
	./$(BUILD)/keel2 test tests/lang_test.keel
	./$(BUILD)/keel2 test tests/stdlib_test.keel
	./$(BUILD)/keel2 test examples/orders_api/main.keel

example: bootstrap
	./$(BUILD)/keel2 build --release examples/orders_api/main.keel -o $(BUILD)/orders_api

bench: example
	$(CC) -O3 examples/orders_api/bench.c -lpthread -o $(BUILD)/bench
	python3 examples/orders_api/run_bench.py

clean:
	rm -rf $(BUILD) bootstrap/target
