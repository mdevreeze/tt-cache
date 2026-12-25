noop                     incr    6.1s  cold   40.6s  compiled   0/56  tests OK
leaf-internal            incr    5.2s  cold   52.7s  compiled   1/56  tests OK
core-internal            incr    6.0s  cold   40.4s  compiled   1/56  tests OK
core-comment             incr    4.5s  cold   65.9s  compiled   1/56  tests OK
core-public-api          incr   22.1s  cold   72.8s  compiled  51/56  tests OK
abstractions-public-api  incr   14.1s  cold   40.4s  compiled  55/56  tests OK
mid-public-api           incr    6.6s  cold   74.8s  compiled   5/56  tests OK
add-file                 incr    5.4s  cold   39.7s  compiled   5/56  tests OK
delete-file              incr    5.6s  cold   75.5s  compiled   5/56  tests OK
embedded-resource        incr   13.8s  cold   55.9s  compiled   1/56  tests OK
generator-input          incr    5.3s  cold   54.2s  compiled   5/56  tests OK
generator-code           incr   37.0s  cold   50.8s  compiled  51/56  tests OK
csproj-edit              incr   10.3s  cold   67.3s  compiled   1/56  tests OK
shared-props             incr   21.4s  cold   36.7s  compiled  56/56  tests OK
package-bump             incr   17.8s  cold   44.5s  compiled  56/56  tests OK
multi-target-public      incr    5.6s  cold   78.1s  compiled   3/56  tests OK
branch-switch            incr    9.0s  cold   78.8s  compiled   7/56  tests OK

SDK 10.0.405, net10.0, Spike.slnx, 56 project-TFM builds, 12 cores

| scenario | expected | incremental | cold | compiled (project[tfm]) |
|---|---|---|---|---|
| noop | 0 compiles | 6.1s | 40.6s | - |
| leaf-internal | Services.01 compiles; dependents skip compile (ref asm same) | 5.2s | 52.7s | Services.01[net10.0] |
| core-internal | Core.Common only; ~all dependents just copy | 6.0s | 40.4s | Core.Common[net10.0] |
| core-comment | Core.Common compiles, output identical | 4.5s | 65.9s | Core.Common[net10.0] |
| core-public-api | Common + every Domain/Infra/Service/Test/App | 22.1s | 72.8s | 51 projects |
| abstractions-public-api | everything (both TFMs of the root) | 14.1s | 40.4s | 55 projects |
| mid-public-api | Domain.01, Infra.01, Services.01, Tests.01, Apps | 6.6s | 74.8s | App.Api[net10.0], Domain.01[net10.0], Infra.01[net10.0], Services.01[net10.0], Tests.01[net10.0] |
| add-file | like mid-public-api (adds a public type) | 5.4s | 39.7s | App.Api[net10.0], Domain.01[net10.0], Infra.01[net10.0], Services.01[net10.0], Tests.01[net10.0] |
| delete-file | like mid-public-api (removes a public type) | 5.6s | 75.5s | App.Api[net10.0], Domain.01[net10.0], Infra.01[net10.0], Services.01[net10.0], Tests.01[net10.0] |
| embedded-resource | Services.00 rebuilds; ref asm same | 13.8s | 55.9s | Services.00[net10.0] |
| generator-input | Domain.01 only (generated type is internal) | 5.3s | 54.2s | App.Api[net10.0], Domain.01[net10.0], Infra.01[net10.0], Services.01[net10.0], Tests.01[net10.0] |
| generator-code | Core.Generators + every Domain (analyzer changed) | 37.0s | 50.8s | 51 projects |
| csproj-edit | Infra.01 re-evaluates; compile if options change | 10.3s | 67.3s | Infra.01[net10.0] |
| shared-props | every project | 21.4s | 36.7s | 56 projects |
| package-bump | restore + every Infra and dependents | 17.8s | 44.5s | 56 projects |
| multi-target-public | Shared.Contracts (2 TFMs) + App.Api | 5.6s | 78.1s | App.Api[net10.0], Shared.Contracts[net10.0], Shared.Contracts[net9.0] |
| branch-switch | union of leaf-internal, generator-input, multi-target-public | 9.0s | 78.8s | 7 projects |
