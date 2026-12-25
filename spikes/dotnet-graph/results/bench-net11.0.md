noop                     incr    3.7s  cold   49.9s  compiled   0/56  tests OK
leaf-internal            incr    5.2s  cold   50.6s  compiled   1/56  tests OK
core-internal            incr    6.4s  cold   39.3s  compiled   1/56  tests OK
core-comment             incr   10.6s  cold   71.9s  compiled   1/56  tests OK
core-public-api          incr   12.6s  cold   75.8s  compiled  51/56  tests OK
abstractions-public-api  incr   11.1s  cold   41.7s  compiled  55/56  tests OK
mid-public-api           incr   10.4s  cold   71.7s  compiled   5/56  tests OK
add-file                 incr    4.5s  cold   46.6s  compiled   5/56  tests OK
delete-file              incr    8.6s  cold   70.8s  compiled   5/56  tests OK
embedded-resource        incr    5.9s  cold   41.4s  compiled   1/56  tests OK
generator-input          incr    4.5s  cold   46.7s  compiled   5/56  tests OK
generator-code           incr   29.8s  cold   38.8s  compiled  51/56  tests OK
csproj-edit              incr    3.6s  cold   41.0s  compiled   1/56  tests OK
shared-props             incr   28.1s  cold   62.4s  compiled  56/56  tests OK
package-bump             incr   13.3s  cold   37.3s  compiled  56/56  tests OK
multi-target-public      incr    2.5s  cold   41.9s  compiled   3/56  tests OK
branch-switch            incr    5.9s  cold   74.1s  compiled   7/56  tests OK

SDK 11.0.101, net11.0, Spike.slnx, 56 project-TFM builds, 12 cores

| scenario | expected | incremental | cold | compiled (project[tfm]) |
|---|---|---|---|---|
| noop | 0 compiles | 3.7s | 49.9s | - |
| leaf-internal | Services.01 compiles; dependents skip compile (ref asm same) | 5.2s | 50.6s | Services.01[net11.0] |
| core-internal | Core.Common only; ~all dependents just copy | 6.4s | 39.3s | Core.Common[net11.0] |
| core-comment | Core.Common compiles, output identical | 10.6s | 71.9s | Core.Common[net11.0] |
| core-public-api | Common + every Domain/Infra/Service/Test/App | 12.6s | 75.8s | 51 projects |
| abstractions-public-api | everything (both TFMs of the root) | 11.1s | 41.7s | 55 projects |
| mid-public-api | Domain.01, Infra.01, Services.01, Tests.01, Apps | 10.4s | 71.7s | App.Api[net11.0], Domain.01[net11.0], Infra.01[net11.0], Services.01[net11.0], Tests.01[net11.0] |
| add-file | like mid-public-api (adds a public type) | 4.5s | 46.6s | App.Api[net11.0], Domain.01[net11.0], Infra.01[net11.0], Services.01[net11.0], Tests.01[net11.0] |
| delete-file | like mid-public-api (removes a public type) | 8.6s | 70.8s | App.Api[net11.0], Domain.01[net11.0], Infra.01[net11.0], Services.01[net11.0], Tests.01[net11.0] |
| embedded-resource | Services.00 rebuilds; ref asm same | 5.9s | 41.4s | Services.00[net11.0] |
| generator-input | Domain.01 only (generated type is internal) | 4.5s | 46.7s | App.Api[net11.0], Domain.01[net11.0], Infra.01[net11.0], Services.01[net11.0], Tests.01[net11.0] |
| generator-code | Core.Generators + every Domain (analyzer changed) | 29.8s | 38.8s | 51 projects |
| csproj-edit | Infra.01 re-evaluates; compile if options change | 3.6s | 41.0s | Infra.01[net11.0] |
| shared-props | every project | 28.1s | 62.4s | 56 projects |
| package-bump | restore + every Infra and dependents | 13.3s | 37.3s | 56 projects |
| multi-target-public | Shared.Contracts (2 TFMs) + App.Api | 2.5s | 41.9s | App.Api[net11.0], Shared.Contracts[net10.0], Shared.Contracts[net11.0] |
| branch-switch | union of leaf-internal, generator-input, multi-target-public | 5.9s | 74.1s | 7 projects |
