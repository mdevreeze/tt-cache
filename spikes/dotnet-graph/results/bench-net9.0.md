noop                     incr    2.7s  cold   25.9s  compiled   0/56  tests OK
leaf-internal            incr    2.6s  cold   25.8s  compiled   1/56  tests OK
core-internal            incr    3.0s  cold   26.2s  compiled   1/56  tests OK
core-comment             incr    3.0s  cold   27.4s  compiled   1/56  tests OK
core-public-api          incr    9.4s  cold   26.4s  compiled  51/56  tests OK
abstractions-public-api  incr    9.7s  cold   26.2s  compiled  55/56  tests OK
mid-public-api           incr    3.4s  cold   55.1s  compiled   5/56  tests OK
add-file                 incr   10.1s  cold   48.5s  compiled   5/56  tests OK
delete-file              incr    3.6s  cold   32.9s  compiled   5/56  tests OK
embedded-resource        incr    3.3s  cold   46.3s  compiled   1/56  tests OK
generator-input          incr    9.6s  cold   58.4s  compiled   5/56  tests OK
generator-code           incr   24.2s  cold   29.4s  compiled  51/56  tests OK
csproj-edit              incr    6.1s  cold   31.7s  compiled   1/56  tests OK
shared-props             incr   14.5s  cold   35.2s  compiled  56/56  tests OK
package-bump             incr   13.3s  cold   33.5s  compiled  56/56  tests OK
multi-target-public      incr   12.0s  cold   25.5s  compiled   3/56  tests OK
branch-switch            incr    3.6s  cold   47.2s  compiled   7/56  tests OK

SDK 9.0.317, net9.0, Spike.sln, 56 project-TFM builds, 12 cores

| scenario | expected | incremental | cold | compiled (project[tfm]) |
|---|---|---|---|---|
| noop | 0 compiles | 2.7s | 25.9s | - |
| leaf-internal | Services.01 compiles; dependents skip compile (ref asm same) | 2.6s | 25.8s | Services.01[net9.0] |
| core-internal | Core.Common only; ~all dependents just copy | 3.0s | 26.2s | Core.Common[net9.0] |
| core-comment | Core.Common compiles, output identical | 3.0s | 27.4s | Core.Common[net9.0] |
| core-public-api | Common + every Domain/Infra/Service/Test/App | 9.4s | 26.4s | 51 projects |
| abstractions-public-api | everything (both TFMs of the root) | 9.7s | 26.2s | 55 projects |
| mid-public-api | Domain.01, Infra.01, Services.01, Tests.01, Apps | 3.4s | 55.1s | App.Api[net9.0], Domain.01[net9.0], Infra.01[net9.0], Services.01[net9.0], Tests.01[net9.0] |
| add-file | like mid-public-api (adds a public type) | 10.1s | 48.5s | App.Api[net9.0], Domain.01[net9.0], Infra.01[net9.0], Services.01[net9.0], Tests.01[net9.0] |
| delete-file | like mid-public-api (removes a public type) | 3.6s | 32.9s | App.Api[net9.0], Domain.01[net9.0], Infra.01[net9.0], Services.01[net9.0], Tests.01[net9.0] |
| embedded-resource | Services.00 rebuilds; ref asm same | 3.3s | 46.3s | Services.00[net9.0] |
| generator-input | Domain.01 only (generated type is internal) | 9.6s | 58.4s | App.Api[net9.0], Domain.01[net9.0], Infra.01[net9.0], Services.01[net9.0], Tests.01[net9.0] |
| generator-code | Core.Generators + every Domain (analyzer changed) | 24.2s | 29.4s | 51 projects |
| csproj-edit | Infra.01 re-evaluates; compile if options change | 6.1s | 31.7s | Infra.01[net9.0] |
| shared-props | every project | 14.5s | 35.2s | 56 projects |
| package-bump | restore + every Infra and dependents | 13.3s | 33.5s | 56 projects |
| multi-target-public | Shared.Contracts (2 TFMs) + App.Api | 12.0s | 25.5s | App.Api[net9.0], Shared.Contracts[net8.0], Shared.Contracts[net9.0] |
| branch-switch | union of leaf-internal, generator-input, multi-target-public | 3.6s | 47.2s | 7 projects |
