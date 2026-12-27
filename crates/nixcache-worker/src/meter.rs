//! 每次 fetch 独立计量。直接累计 D1 返回的 meta，避免为观测新增任何读写。
use std::{cell::Cell, ops::Deref, rc::Rc};

use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, from_value, to_string};
use worker::{
    D1Database, D1PreparedStatement, D1Result, Env, Error, Response, Result, wasm_bindgen::JsValue,
};

#[derive(Clone, Copy, Default, Serialize)]
struct Cost {
    queries: u64,
    read: u64,
    written: u64,
}

#[derive(Clone)]
struct Meter(Rc<Cell<Option<Cost>>>);

impl Meter {
    fn add(&self, result: &D1Result) {
        self.0.set(self.0.get().and_then(|mut cost| {
            let meta = result.meta().ok()??;
            cost.queries += 1;
            cost.read += meta.rows_read? as u64;
            cost.written += meta.rows_written? as u64;
            Some(cost)
        }));
    }

    fn check<T>(&self, result: Result<T>) -> Result<T> {
        result.inspect_err(|_| self.0.set(None))
    }
}

#[derive(Clone)]
pub(super) struct RequestEnv(Env, Meter);

impl Deref for RequestEnv {
    type Target = Env;

    fn deref(&self) -> &Env {
        &self.0
    }
}

impl RequestEnv {
    pub(super) fn new(env: Env) -> Self {
        Self(env, Meter(Rc::new(Cell::new(Some(Cost::default())))))
    }

    pub(super) fn d1(&self, name: &str) -> Result<Database> {
        Ok(Database(self.0.d1(name)?, self.1.clone()))
    }

    pub(super) fn report(&self, response: &Response) {
        // 某条语句缺少 meta 时不报告伪精确的总数，统计失败也不改变原请求结果。
        if let Some(cost) = self.1.0.get()
            && let Ok(header) = to_string(&cost)
        {
            let _ = response.headers().set("x-nixcache-d1", &header);
        }
    }
}

pub(super) struct Database(D1Database, Meter);
pub(super) struct Statement(D1PreparedStatement, Meter);

impl Database {
    pub(super) fn prepare(&self, sql: impl Into<String>) -> Statement {
        Statement(self.0.prepare(sql), self.1.clone())
    }

    pub(super) async fn batch(&self, statements: Vec<Statement>) -> Result<Vec<D1Result>> {
        let raw = statements.into_iter().map(|s| s.0).collect();
        let results = self.1.check(self.0.batch(raw).await)?;
        for result in &results {
            self.1.add(result);
        }
        Ok(results)
    }
}

impl Statement {
    pub(super) fn bind(self, values: &[JsValue]) -> Result<Self> {
        Ok(Self(self.0.bind(values)?, self.1))
    }

    pub(super) async fn run(&self) -> Result<D1Result> {
        let result = self.1.check(self.0.run().await)?;
        self.1.add(&result);
        Ok(result)
    }

    pub(super) async fn all(&self) -> Result<D1Result> {
        let result = self.1.check(self.0.all().await)?;
        self.1.add(&result);
        Ok(result)
    }

    // D1 的 first 会丢掉 meta。这些查询本身只返回单行，沿用同一条 SQL 读取结果与计量。
    pub(super) async fn first<T: DeserializeOwned>(
        &self,
        column: Option<&str>,
    ) -> Result<Option<T>> {
        let result = self.all().await?;
        let Some(column) = column else {
            return Ok(result.results::<T>()?.into_iter().next());
        };
        let Some(mut row) = result.results::<Value>()?.into_iter().next() else {
            return Ok(None);
        };
        let value = row
            .get_mut(column)
            .ok_or_else(|| Error::RustError("column".into()))?;
        Ok(from_value(value.take())?)
    }
}
