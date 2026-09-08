CARGO_CMD ?= ./scripts/cargo_local.sh
TRADER ?= ../strategies/round4.py
DAY ?=
PRODUCTS ?= summary
PERSIST ?= 0
CARRY ?= 0
FLAT ?= 0
FLAGS = $(if $(filter 1,$(PERSIST)),--persist,) $(if $(filter 1,$(CARRY)),--carry,) $(if $(filter 1,$(FLAT)),--flat,)
DAY_ARG = $(if $(filter-out all,$(DAY)),--day=$(DAY),)

.PHONY: round1 round2 round4 test build tutorial clean
round1 round2:
	$(CARGO_CMD) run --locked --release -- --trader ../strategies/$@.py --dataset $@ $(DAY_ARG) --products "$(PRODUCTS)" --artifact-mode none

round4:
	$(CARGO_CMD) run --locked --release -- --trader "$(TRADER)" --dataset round4 $(DAY_ARG) --products "$(PRODUCTS)" $(FLAGS)

tutorial:
	$(CARGO_CMD) run --locked -- --trader tests/fixtures/smoke_trader.py --dataset tutorial $(DAY_ARG) --products "$(PRODUCTS)" $(FLAGS)

test:
	$(CARGO_CMD) test --locked

build:
	$(CARGO_CMD) build --locked --release

clean:
	$(CARGO_CMD) clean
