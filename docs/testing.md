# Kruxia Flow Testing Guide

This guide covers testing practices, test coverage tracking, and testing workflows for the Kruxia Flow project.

## Table of Contents

- [Running Tests](#running-tests)
- [Test Coverage](#test-coverage)
- [Test Organization](#test-organization)
- [Coverage Goals](#coverage-goals)
- [CI/CD Integration](#cicd-integration)

## Running Tests

Kruxia Flow uses a unified test script at `scripts/test.sh` for all testing needs.

### Basic Usage

```bash
# Run all tests
./scripts/test.sh

# Run with verbose output
./scripts/test.sh --verbose

# Run tests for a specific crate
./scripts/test.sh -p kruxiaflow-api

# Show all options
./scripts/test.sh --help
```

### Test Types

```bash
# Unit tests only (--lib)
./scripts/test.sh --unit

# Integration tests only (--tests)
./scripts/test.sh --integration

# Documentation tests only (--doc)
./scripts/test.sh --doc
```

### The machine shop

`machines/` holds small workflows called machines, each inspired by a physical machine, and runs them against a real API server, orchestrator and std worker. A machine is either simple (one engine function) or compound (about three). A machine that reproduces a known bug is a **trap**: it's reported as "known broken" until its fix lands, and doesn't fail the run. On 0.15.1 no machine is a trap, so any run that doesn't do what its card says fails the test.

```bash
# One machine at a time, then every machine at once
cargo test -p kruxiaflow-machine-shop --test machine_shop -- --nocapture
```

Each run also writes a results file and two views of the results, `stack.html` and `floor.html`, under `target/tmp/machine-shop/`. Each run records a footprint (wall time, workflow events, event payload bytes, activity queue rows and, in bench mode, the engine's connections) and the host it ran on (`MACHINE_SHOP_HOST`, or `<os>/<arch>`).

```bash
# Give every run a twin that has the plug pulled partway through
MACHINE_SHOP_PLUG=on cargo test -p kruxiaflow-machine-shop --test machine_shop -- --nocapture
```

Pulling the plug aborts the engine's in-process tasks, which drops their connections and rolls back their open transactions; it is not a process kill and not a database power loss. The twin runs to the end on a restarted engine, and its outcome is compared with the uninterrupted run's. The card format, the modes, plug mode, the results file and the views are described in [`machines/README.md`](../machines/README.md).

### Debugging Tests

```bash
# Show test output (don't capture)
./scripts/test.sh --nocapture

# Verbose + nocapture
./scripts/test.sh --verbose --nocapture
```

### Skipping Database Setup

```bash
# Skip DB setup if database is already configured
./scripts/test.sh --skip-db-setup
```

## Test Coverage

Kruxia Flow uses `cargo-llvm-cov` for accurate, cross-platform test coverage tracking.

### Installing Coverage Tools

```bash
# Install cargo-llvm-cov
./scripts/test.sh --install-coverage

# Or manually
cargo install cargo-llvm-cov
```

### Running Tests with Coverage

```bash
# Run tests with coverage summary in terminal
./scripts/test.sh --coverage

# Generate HTML coverage report and open in browser
./scripts/test.sh --coverage-html

# Generate lcov format for CI/CD (e.g., Codecov)
./scripts/test.sh --coverage-ci
```

### Coverage Reports

After running with `--coverage-html`, the HTML report will be at:
```
target/llvm-cov/html/index.html
```

After running with `--coverage-ci`, the lcov report will be at:
```
coverage/lcov.info
```

### Coverage by Package

```bash
# Coverage for a specific crate
./scripts/test.sh --coverage -p kruxiaflow-api

# HTML report for API crate only
./scripts/test.sh --coverage-html -p kruxiaflow-api
```

## Test Organization

### Directory Structure

```
kruxiaflow/
├── core/
│   ├── src/
│   │   └── *.rs              # Source files with inline unit tests
│   └── tests/
│       └── *_test.rs          # Integration tests
├── api/
│   ├── src/
│   │   └── *.rs              # Source files with inline unit tests
│   └── tests/
│       ├── health_integration_tests.rs
│       └── error_handling_test.rs
├── activity/
│   └── ...
└── scripts/
    └── test.sh                # Unified test runner
```

### Test Naming Conventions

**Unit Tests** (inline with source):
```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_function_name() {
        // Test implementation
    }

    #[tokio::test]
    async fn test_async_function() {
        // Async test
    }
}
```

**Integration Tests** (in tests/ directory):
```rust
// tests/feature_integration_test.rs

#[tokio::test]
#[serial]  // Use serial_test for database tests
async fn test_feature_end_to_end() {
    // Integration test
}
```

### Test Markers

- `#[test]` - Standard synchronous test
- `#[tokio::test]` - Async test (requires tokio)
- `#[serial]` - Sequential execution (for database tests)
- `#[ignore]` - Skip by default (run with --ignored)

## Coverage Goals

Kruxia Flow aims for high test coverage to ensure production reliability:

### Target Coverage by Component
| Component                |  Target | Current | Notes                              |
|:------------------------ |:------:|-------:|:-----------------------------------|
| **Core (Orchestrator)**  | 90%+   | TBD    | Critical path — workflow execution  |
| **Core (Queue)**         | 90%+   | TBD    | Critical path — task distribution   |
| **Core (Event Source)**  | 85%+   | TBD    | Core infrastructure                 |
| **API (Handlers)**       | 85%+   | ~95%   | User-facing endpoints               |
| **API (Error Handling)** | 95%+   | 100%   | Error paths must be tested          |
| **Activity (Worker)**    | 85%+   | TBD    | Activity execution                  |
| **Dashboard**            | 70%+   | TBD    | UI/frontend code                    |
| **Overall**              | 80%+   | TBD    | Project-wide target                 |

### Exclusions

The following are excluded from coverage requirements:
- Generated code (build.rs)
- Test code itself (tests/)
- Example code (examples/)
- Dashboard frontend (TypeScript/React)

### Reviewing Coverage

```bash
# Generate HTML report for detailed analysis
./scripts/test.sh --coverage-html

# Check specific module coverage
# (View in HTML report)
```

Look for:
- ✅ **Green lines**: Executed by tests
- ❌ **Red lines**: Not covered by tests
- ⚠️ **Yellow lines**: Partially covered (branches)

### Improving Coverage

1. **Identify gaps**: Run `--coverage-html` and review uncovered lines
2. **Write tests**: Add unit or integration tests for uncovered code
3. **Test error paths**: Ensure error handling is tested
4. **Test edge cases**: Boundary conditions, empty inputs, etc.
5. **Verify**: Re-run coverage to confirm improvement

## CI/CD Integration

### GitHub Actions Example

```yaml
name: Tests and Coverage

on: [push, pull_request]

jobs:
  test:
    runs-on: ubuntu-latest
    
    services:
      postgres:
        image: postgres:15
        env:
          POSTGRES_USER: kruxiaflow
          POSTGRES_PASSWORD: kruxiaflow_dev
          POSTGRES_DB: kruxiaflow_test
        ports:
          - 5433:5432
        options: >-
          --health-cmd pg_isready
          --health-interval 10s
          --health-timeout 5s
          --health-retries 5

    steps:
      - uses: actions/checkout@v3
      
      - uses: dtolnay/rust-toolchain@stable
      
      - name: Cache dependencies
        uses: actions/cache@v3
        with:
          path: |
            ~/.cargo
            target/
          key: ${{ runner.os }}-cargo-${{ hashFiles('**/Cargo.lock') }}
      
      - name: Install sqlx-cli
        run: cargo install sqlx-cli --no-default-features --features postgres
      
      - name: Install cargo-llvm-cov
        run: cargo install cargo-llvm-cov
      
      - name: Run migrations
        run: sqlx migrate run
        env:
          DATABASE_URL: postgres://kruxiaflow:kruxiaflow_dev@localhost:5433/kruxiaflow_test
      
      - name: Run tests with coverage
        run: ./scripts/test.sh --coverage-ci --skip-db-setup
        env:
          DATABASE_URL: postgres://kruxiaflow:kruxiaflow_dev@localhost:5433/kruxiaflow_test
      
      - name: Upload coverage to Codecov
        uses: codecov/codecov-action@v3
        with:
          files: coverage/lcov.info
          fail_ci_if_error: true
```

### Local Pre-commit Workflow

```bash
# Before committing
./scripts/test.sh --coverage

# Ensure no regressions
# - All tests pass
# - Coverage doesn't drop significantly
```

## Best Practices

### Writing Testable Code

1. **Small functions**: Easier to test in isolation
2. **Dependency injection**: Pass dependencies as parameters
3. **Avoid global state**: Makes tests independent
4. **Use traits**: Enable mocking and test doubles
5. **Error handling**: Return Result<T, E> for testability

### Test Quality

1. **Arrange-Act-Assert**: Clear test structure
2. **One assertion per test**: When possible
3. **Descriptive names**: `test_workflow_submission_with_invalid_json_returns_422`
4. **Test error paths**: Not just happy paths
5. **Avoid flaky tests**: Use `serial_test` for shared resources
6. **Timing bounds that hold under load**: A full parallel run is slow, and
   event delivery waits for every open writing transaction on the PostgreSQL
   instance, other tests' included. So start the clock where the behaviour
   under test starts (after a publish returns, not before), and set the bound
   far from what the alternative would take: a test that a wake shortens a
   30 s idle wait can allow 10 s, not 1 s. A control test can check that the
   alternative misses the bound (`test_unannounced_event_waits_past_the_wake_bound`).

### Database Tests

```rust
use serial_test::serial;

#[tokio::test]
#[serial]  // Database tests must not run in parallel
async fn test_database_operation() {
    let pool = setup_test_pool().await;
    
    // Run migrations
    sqlx::migrate!("../migrations")
        .run(&pool)
        .await
        .expect("Migrations failed");
    
    // Test implementation
}
```

### Tests That Change Environment Variables

The tests in one binary share one process environment. A plain `cargo test` runs them in parallel inside that process; nextest gives each test a process of its own. So a test that changes a variable another test reads:

1. puts it back with `EnvVarGuard` (`kruxiaflow/src/test_env.rs`), which restores the variable when the test ends, even if it fails;
2. is `#[serial]`, and so is every test that reads that variable.

`#[sqlx::test]` reads `DATABASE_URL` as each test starts, so `#[serial]` goes below it, where it also covers that read:

```rust
#[sqlx::test(migrations = "../migrations")]
#[serial]
async fn test_with_database(pool: PgPool) {
    // ...
}

#[test]
#[serial]
fn test_database_url_from_env() {
    let _database_url = crate::test_env::EnvVarGuard::new("DATABASE_URL");
    unsafe { std::env::set_var("DATABASE_URL", "postgres://localhost/test") };
    // ...
}
```

### Async Tests

```rust
#[tokio::test]
async fn test_async_function() {
    let result = async_function().await;
    assert_eq!(result, expected);
}
```

## Troubleshooting

### Coverage Tool Not Found

```bash
# Install it
./scripts/test.sh --install-coverage

# Or manually
cargo install cargo-llvm-cov
```

### Tests Fail Only with Coverage

This is rare but can happen. Try:
```bash
# Clean and rebuild
cargo clean
./scripts/test.sh --coverage
```

### Database Connection Issues

Ensure PostgreSQL is running:
```bash
# Start database
docker-compose up -d postgres

# Run tests
./scripts/test.sh
```

The test script handles DATABASE_URL automatically.

### Slow Tests

```bash
# Run specific crate only
./scripts/test.sh -p kruxiaflow-api

# Run unit tests only (faster)
./scripts/test.sh --unit

# Skip database setup if DB is already ready
./scripts/test.sh --skip-db-setup
```

## Resources

- [cargo-llvm-cov documentation](https://github.com/taiki-e/cargo-llvm-cov)
- [Rust testing guide](https://doc.rust-lang.org/book/ch11-00-testing.html)
- [tokio testing](https://tokio.rs/tokio/topics/testing)
- [serial_test crate](https://docs.rs/serial_test/)
