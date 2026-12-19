"""Create small, real CSV, Parquet, Delta, Iceberg and DuckLake tables in test MinIO."""

import io
import os
import time
from urllib.parse import urlparse

import boto3
import duckdb
import pyarrow as pa
import pyarrow.parquet as pq
from deltalake import write_deltalake
from pyiceberg.catalog.sql import SqlCatalog


BUCKET = "omni-test"
EXTRA_BUCKET = "omni-extra"
ENDPOINT = os.environ["AWS_ENDPOINT_URL"]
ACCESS_KEY = os.environ["AWS_ACCESS_KEY_ID"]
SECRET_KEY = os.environ["AWS_SECRET_ACCESS_KEY"]
REGION = os.environ["AWS_DEFAULT_REGION"]

s3 = boto3.client(
    "s3", endpoint_url=ENDPOINT, region_name=REGION,
    aws_access_key_id=ACCESS_KEY, aws_secret_access_key=SECRET_KEY,
)
for attempt in range(30):
    try:
        s3.list_buckets()
        break
    except Exception:
        if attempt == 29:
            raise
        time.sleep(2)

try:
    s3.create_bucket(Bucket=BUCKET)
except s3.exceptions.BucketAlreadyOwnedByYou:
    pass
try:
    s3.create_bucket(Bucket=EXTRA_BUCKET)
except s3.exceptions.BucketAlreadyOwnedByYou:
    pass

data = pa.table({"id": pa.array([1, 2, 3], pa.int64()), "amount": pa.array([10, 20, 30], pa.int64())})
s3.put_object(Bucket=BUCKET, Key="csv/orders.csv", Body=b"id,amount\n1,10\n2,20\n3,30\n")
s3.put_object(Bucket=EXTRA_BUCKET, Key="csv/customers.csv", Body=b"id,name\n1,Ada\n2,Lin\n3,Sam\n")
parquet_bytes = io.BytesIO()
pq.write_table(data, parquet_bytes)
s3.put_object(Bucket=BUCKET, Key="parquet/orders.parquet", Body=parquet_bytes.getvalue())

write_deltalake(
    f"s3://{BUCKET}/delta/orders", data, mode="overwrite",
    storage_options={
        "AWS_ACCESS_KEY_ID": ACCESS_KEY,
        "AWS_SECRET_ACCESS_KEY": SECRET_KEY,
        "AWS_REGION": REGION,
        "AWS_ENDPOINT_URL": ENDPOINT,
        "AWS_S3_ALLOW_UNSAFE_RENAME": "true",
        "allow_http": "true",
    },
)

catalog = SqlCatalog(
    "omni", uri="sqlite:////tmp/omni-iceberg-catalog.db",
    warehouse=f"s3://{BUCKET}/iceberg",
    **{
        "py-io-impl": "pyiceberg.io.pyarrow.PyArrowFileIO",
        "s3.endpoint": ENDPOINT,
        "s3.access-key-id": ACCESS_KEY,
        "s3.secret-access-key": SECRET_KEY,
        "s3.region": REGION,
    },
)
catalog.create_namespace_if_not_exists("default")
# Re-runs reuse the container's catalog: start the Iceberg table over instead of failing
# with TableAlreadyExistsError (or appending duplicate snapshots).
if catalog.table_exists("default.orders"):
    catalog.drop_table("default.orders")
for page in s3.get_paginator("list_objects_v2").paginate(Bucket=BUCKET, Prefix="iceberg/orders/"):
    keys = [{"Key": item["Key"]} for item in page.get("Contents", [])]
    if keys:
        s3.delete_objects(Bucket=BUCKET, Delete={"Objects": keys})
table = catalog.create_table("default.orders", schema=data.schema, location=f"s3://{BUCKET}/iceberg/orders")
table.append(data)
metadata = urlparse(table.metadata_location)
s3.copy_object(
    Bucket=BUCKET,
    CopySource={"Bucket": metadata.netloc, "Key": metadata.path.lstrip("/")},
    Key="iceberg/orders/metadata/current.metadata.json",
)

# DuckLake: DuckDB catalog file at ducklake/omni.ducklake, data under ducklake/data/.
# Written with the DuckDB version the app links, so the catalog format matches.
for page in s3.get_paginator("list_objects_v2").paginate(Bucket=BUCKET, Prefix="ducklake/"):
    keys = [{"Key": item["Key"]} for item in page.get("Contents", [])]
    if keys:
        s3.delete_objects(Bucket=BUCKET, Delete={"Objects": keys})
lake_catalog = "/tmp/omni.ducklake"
for leftover in (lake_catalog, lake_catalog + ".wal"):
    if os.path.exists(leftover):
        os.remove(leftover)
endpoint = urlparse(ENDPOINT)
lake = duckdb.connect()
lake.execute("LOAD httpfs; LOAD ducklake;")
lake.execute(
    f"CREATE SECRET (TYPE s3, KEY_ID '{ACCESS_KEY}', SECRET '{SECRET_KEY}', REGION '{REGION}', "
    f"ENDPOINT '{endpoint.netloc}', URL_STYLE 'path', USE_SSL {str(endpoint.scheme == 'https').lower()})"
)
# No data inlining: small inserts would stay in the catalog, with no Parquet file
# under DATA_PATH for the app's table listing (ducklake_list_files) to find.
lake.execute(
    f"ATTACH 'ducklake:{lake_catalog}' AS lake "
    f"(DATA_PATH 's3://{BUCKET}/ducklake/data/', DATA_INLINING_ROW_LIMIT 0)"
)
lake.execute("CREATE TABLE lake.main.orders AS SELECT * FROM data")
lake.execute("DETACH lake")
lake.close()
s3.upload_file(lake_catalog, BUCKET, "ducklake/omni.ducklake")

print("S3 fixtures ready: CSV, Parquet, Delta, Iceberg, DuckLake, second bucket")
