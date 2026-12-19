FROM python:3.12-slim

RUN pip install --no-cache-dir \
    boto3==1.40.18 \
    pyarrow==21.0.0 \
    deltalake==1.1.4 \
    "pyiceberg[pyarrow,sql-sqlite]==0.10.0" \
    duckdb==2.0.1
# DuckLake and S3 extensions at build time, so the fixture run needs no download.
RUN python -c "import duckdb; c = duckdb.connect(); c.install_extension('httpfs'); c.install_extension('ducklake')"

WORKDIR /fixtures
COPY generate.py .
CMD ["python", "generate.py"]
