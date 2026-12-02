SELECT
  `kwords`.`events_v1`.`content_company_id` AS `content_company_id`,
  `table_26`.`name` AS `table_26__name`
FROM
  `kwords`.`events_v1`
  LEFT JOIN (
    SELECT
      `kwords`.`companies`.`name` AS `name`,
      `kwords`.`companies`.`id` AS `id`
    FROM
      `kwords`.`companies`
  ) AS `table_26` ON `kwords`.`events_v1`.`content_company_id` = `table_26`.`id`
WHERE
  (
    (`kwords`.`events_v1`.`content_company_id` IS NOT NULL)
    AND (`notEmpty` (`kwords`.`events_v1`.`content_company_id`) = 1)
  )
  AND (
    `positionCaseInsensitiveUTF8` (`table_26`.`name`, 'Rewo') > 0
  )
GROUP BY
  `kwords`.`events_v1`.`content_company_id`,
  `table_26`.`name`
ORDER BY
  `table_26`.`name` ASC,
  `kwords`.`events_v1`.`content_company_id` ASC
LIMIT
  1000
