// Le contrat avec une application : le SDK AWS pour .NET, réglé et appelé comme le fait Tafarina.
//   dotnet run -- <adresse> <clé d'accès> <clé secrète>
using System.Net;
using System.Security.Cryptography;
using Amazon.Runtime;
using Amazon.S3;
using Amazon.S3.Model;

AmazonS3Client Client(string secret) => new(
    new BasicAWSCredentials(args[1], secret),
    new AmazonS3Config
    {
        ServiceURL = args[0],
        AuthenticationRegion = "us-east-1",
        ForcePathStyle = true,
        Timeout = TimeSpan.FromSeconds(30),
        MaxErrorRetry = 1,
        RequestChecksumCalculation = RequestChecksumCalculation.WHEN_REQUIRED,
        ResponseChecksumValidation = ResponseChecksumValidation.WHEN_REQUIRED,
    });

async Task Put(AmazonS3Client client, string key, byte[] content, string type) =>
    await client.PutObjectAsync(new PutObjectRequest
    {
        BucketName = "tafarina", Key = key, InputStream = new MemoryStream(content), ContentType = type,
        AutoCloseStream = false, UseChunkEncoding = false,
    });

async Task<string> Code(Func<Task> action)
{
    try { await action(); return "aucune erreur"; }
    catch (AmazonS3Exception e) { return $"{(int)e.StatusCode} {e.ErrorCode}"; }
}

void Expect(string what, string expected, string actual)
{
    if (expected != actual) { Console.Error.WriteLine($"ÉCHEC {what} : {expected} attendu, {actual} reçu"); Environment.Exit(1); }
    Console.WriteLine($"ok    {what}");
}

using var s3 = Client(args[2]);
foreach (var size in new[] { 0, 1, 65_536, 1_000_003, 10 * 1024 * 1024, 100 * 1024 * 1024 })
{
    var key = $"pieces-jointes/ticket/42/{Guid.NewGuid():N}";
    var content = RandomNumberGenerator.GetBytes(size);
    await Put(s3, key, content, "application/pdf");
    using (var response = await s3.GetObjectAsync("tafarina", key))
    {
        using var read = new MemoryStream();
        await response.ResponseStream.CopyToAsync(read);
        Expect($"{size} octets déposés puis relus", "True", read.ToArray().AsSpan().SequenceEqual(content).ToString());
        Expect("type rendu", "application/pdf", response.Headers.ContentType);
    }
    await s3.DeleteObjectAsync("tafarina", key);
    Expect("objet supprimé", "404 NoSuchKey", await Code(() => s3.GetObjectAsync("tafarina", key)));
}
await s3.DeleteObjectAsync("tafarina", "jamais/deposé");
Expect("supprimer un objet absent", "ok", "ok");
foreach (var key in new[] { "avec espace/é à ü/+&=?#%.txt", "a//b", "tilde~(1)'!*.txt" })
{
    await Put(s3, key, [1, 2, 3], "text/plain");
    using var response = await s3.GetObjectAsync("tafarina", key);
    Expect($"clé « {key} »", "3", response.ContentLength.ToString());
}
Expect("objet trop grand", "400 EntityTooLarge", await Code(() => Put(s3, "trop", new byte[100 * 1024 * 1024 + 1], "text/plain")));
Expect("autre seau", "404 NoSuchBucket", await Code(() => s3.GetObjectAsync("autre", "x")));
Expect("fonction absente", "501 NotImplemented", await Code(() => s3.ListObjectsV2Async(new() { BucketName = "tafarina" })));
using var wrong = Client(new string('0', 64));
Expect("mauvaise clé secrète", "403 SignatureDoesNotMatch", await Code(() => Put(wrong, "x", [1], "text/plain")));
await Task.WhenAll(Enumerable.Range(0, 200).Select(async i =>
{
    var content = RandomNumberGenerator.GetBytes(50_000 + i);
    await Put(s3, $"ensemble/{i}", content, "text/plain");
    using var response = await s3.GetObjectAsync("tafarina", $"ensemble/{i}");
    using var read = new MemoryStream();
    await response.ResponseStream.CopyToAsync(read);
    if (!read.ToArray().AsSpan().SequenceEqual(content)) throw new Exception($"objet {i} différent");
}));
Expect("200 dépôts et lectures ensemble", "ok", "ok");
