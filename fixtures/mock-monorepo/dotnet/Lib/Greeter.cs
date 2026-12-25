using Newtonsoft.Json;

namespace Lib;

public static class Greeter
{
    public static string Greet(string name) => JsonConvert.SerializeObject(new { greeting = $"Hello, {name}" });
}
