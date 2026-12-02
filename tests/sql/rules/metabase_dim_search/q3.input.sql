SELECT
  `kwords`.`events_v1`.`content_site_id` AS `content_site_id`,
  `table_27`.`name` AS `table_27__name`
FROM
  `kwords`.`events_v1`
  LEFT JOIN (
    SELECT
      `kwords`.`sites`.`id` AS `id`,
      `kwords`.`sites`.`name` AS `name`,
      `kwords`.`sites`.`company_id` AS `company_id`
    FROM
      `kwords`.`sites`
  ) AS `table_27` ON `kwords`.`events_v1`.`content_site_id` = `table_27`.`id`
WHERE
  (
    (`kwords`.`events_v1`.`content_site_id` IS NOT NULL)
    AND (`notEmpty` (`kwords`.`events_v1`.`content_site_id`) = 1)
  )
  AND (
    `kwords`.`events_v1`.`content_company_id` = '533228c0-093b-4353-8c03-467b79f5dba9'
  )
  AND (
    `positionCaseInsensitiveUTF8` (`table_27`.`name`, 'pop') > 0
  )
GROUP BY
  `kwords`.`events_v1`.`content_site_id`,
  `table_27`.`name`
ORDER BY
  `table_27`.`name` ASC,
  `kwords`.`events_v1`.`content_site_id` ASC
LIMIT
  1000
